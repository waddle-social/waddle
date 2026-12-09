//! Shared PubSub node configuration primitives.

use crate::waddle_status_preference::PEP_NODE_WADDLE_STATUS_PREFERENCE;
use crate::waddle_story_reads::PEP_NODE_WADDLE_STORY_READS;
use crate::xep0472::NS_SOCIAL_FEED;
use crate::xep0501::NS_STORIES;
use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

/// Bounded default for XEP-0402 bookmark PEP nodes.
///
/// XEP-0402 needs many persistent bookmark items, but an unbounded node makes
/// authenticated storage growth trivial. This is deliberately much larger than
/// normal client bookmark counts while still finite.
pub const PEP_BOOKMARK_MAX_ITEMS: u32 = 1024;

/// Access model for a PubSub node.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum AccessModel {
    /// Anyone can subscribe to and retrieve items.
    Open,
    /// Only entities in the owner's roster with a subscription can access.
    #[default]
    Presence,
    /// Only entities in specific roster groups can access.
    Roster,
    /// Only explicitly whitelisted JIDs can access.
    Whitelist,
    /// Only the node owner can access.
    Authorize,
}

impl fmt::Display for AccessModel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = match self {
            AccessModel::Open => "open",
            AccessModel::Presence => "presence",
            AccessModel::Roster => "roster",
            AccessModel::Whitelist => "whitelist",
            AccessModel::Authorize => "authorize",
        };
        write!(f, "{s}")
    }
}

impl FromStr for AccessModel {
    type Err = ();

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "open" => Ok(AccessModel::Open),
            "presence" => Ok(AccessModel::Presence),
            "roster" => Ok(AccessModel::Roster),
            "whitelist" => Ok(AccessModel::Whitelist),
            "authorize" => Ok(AccessModel::Authorize),
            _ => Err(()),
        }
    }
}

/// Publish model for a PubSub node.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum PublishModel {
    /// Only node owners can publish.
    Publishers,
    /// Only subscribers can publish.
    Subscribers,
    /// Anyone can publish.
    #[default]
    Open,
}

impl fmt::Display for PublishModel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = match self {
            PublishModel::Publishers => "publishers",
            PublishModel::Subscribers => "subscribers",
            PublishModel::Open => "open",
        };
        write!(f, "{s}")
    }
}

impl FromStr for PublishModel {
    type Err = ();

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "publishers" => Ok(PublishModel::Publishers),
            "subscribers" => Ok(PublishModel::Subscribers),
            "open" => Ok(PublishModel::Open),
            _ => Err(()),
        }
    }
}

/// XEP-0060 `pubsub#type` profile identifier for a PubSub node.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub enum PubSubNodeType {
    /// An XEP-0503 Space.
    Space,
    /// A node containing social-feed posts.
    PubsubSocialFeed,
    /// A node containing social-feed stories.
    PubsubSocialFeedStories,
}

impl PubSubNodeType {
    /// Borrow the stored text or canonical protocol token without allocating.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            PubSubNodeType::Space => "urn:xmpp:spaces:0",
            PubSubNodeType::PubsubSocialFeed => NS_SOCIAL_FEED,
            PubSubNodeType::PubsubSocialFeedStories => NS_STORIES,
        }
    }
}

impl fmt::Display for PubSubNodeType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.as_str())
    }
}

impl FromStr for PubSubNodeType {
    type Err = ();

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "urn:xmpp:spaces:0" => Ok(PubSubNodeType::Space),
            NS_SOCIAL_FEED => Ok(PubSubNodeType::PubsubSocialFeed),
            NS_STORIES => Ok(PubSubNodeType::PubsubSocialFeedStories),
            _ => Err(()),
        }
    }
}

/// When to send the last published item to a subscriber.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum SendLastPublishedItem {
    /// Never send the last item automatically.
    Never,
    /// Send on subscription only.
    OnSub,
    /// Send on subscription and when the contact becomes available.
    #[default]
    OnSubAndPresence,
}

impl fmt::Display for SendLastPublishedItem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = match self {
            SendLastPublishedItem::Never => "never",
            SendLastPublishedItem::OnSub => "on_sub",
            SendLastPublishedItem::OnSubAndPresence => "on_sub_and_presence",
        };
        write!(f, "{s}")
    }
}

impl FromStr for SendLastPublishedItem {
    type Err = ();

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "never" => Ok(SendLastPublishedItem::Never),
            "on_sub" => Ok(SendLastPublishedItem::OnSub),
            "on_sub_and_presence" => Ok(SendLastPublishedItem::OnSubAndPresence),
            _ => Err(()),
        }
    }
}

/// Shared node configuration for PubSub / PEP nodes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeConfig {
    /// Policy governing who may subscribe to or retrieve node items.
    pub access_model: AccessModel,
    /// Policy governing who may publish items to the node.
    pub publish_model: PublishModel,
    /// Whether the node is a leaf or a collection.
    pub node_type: Option<PubSubNodeType>,
    /// Maximum number of retained or returned items.
    pub max_items: u32,
    /// Whether published items persist in node storage.
    pub persist_items: bool,
    /// Whether notifications include item payloads.
    pub deliver_payloads: bool,
    /// Whether item retractions generate notifications.
    pub notify_retract: bool,
    /// Whether deleting the node generates notifications.
    pub notify_delete: bool,
    /// Policy for sending the most recently published item to subscribers.
    pub send_last_published_item: SendLastPublishedItem,
    /// `pubsub#roster_groups_allowed` (XEP-0060 §16.4.4): the owner's roster
    /// groups whose members may subscribe and retrieve items when
    /// `access_model` is `roster`. Empty admits only the owner.
    pub roster_groups_allowed: Vec<String>,
    /// `pubsub#item_expire` (XEP-0060 §16.4.4): seconds after which the
    /// service purges a published item. `None` keeps items until they are
    /// retracted or evicted by `max_items`.
    pub item_expire: Option<u32>,
}

/// Partial node configuration submitted by an XEP-0060 configure form.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NodeConfigPatch {
    /// Policy governing who may subscribe to or retrieve node items.
    pub access_model: Option<AccessModel>,
    /// Policy governing who may publish items to the node.
    pub publish_model: Option<PublishModel>,
    /// Whether the node is a leaf or a collection.
    pub node_type: Option<PubSubNodeType>,
    /// Maximum number of retained or returned items.
    pub max_items: Option<u32>,
    /// Whether published items persist in node storage.
    pub persist_items: Option<bool>,
    /// Whether notifications include item payloads.
    pub deliver_payloads: Option<bool>,
    /// Whether item retractions generate notifications.
    pub notify_retract: Option<bool>,
    /// Whether deleting the node generates notifications.
    pub notify_delete: Option<bool>,
    /// Policy for sending the most recently published item to subscribers.
    pub send_last_published_item: Option<SendLastPublishedItem>,
    /// `pubsub#roster_groups_allowed`, replacing the stored list when present.
    pub roster_groups_allowed: Option<Vec<String>>,
    /// `pubsub#item_expire`, replacing the stored value when present. The
    /// inner `None` is the form value `max`: no limit other than a server
    /// imposed maximum, and this service imposes none.
    pub item_expire: Option<Option<u32>>,
}

impl NodeConfigPatch {
    /// Apply only the supplied configuration fields, preserving all unspecified node settings.
    #[must_use]
    pub fn apply_to(&self, mut config: NodeConfig) -> NodeConfig {
        if let Some(access_model) = self.access_model {
            config.access_model = access_model;
        }
        if let Some(publish_model) = self.publish_model {
            config.publish_model = publish_model;
        }
        if let Some(node_type) = self.node_type {
            config.node_type = Some(node_type);
        }
        if let Some(max_items) = self.max_items {
            config.max_items = max_items;
        }
        if let Some(persist_items) = self.persist_items {
            config.persist_items = persist_items;
        }
        if let Some(deliver_payloads) = self.deliver_payloads {
            config.deliver_payloads = deliver_payloads;
        }
        if let Some(notify_retract) = self.notify_retract {
            config.notify_retract = notify_retract;
        }
        if let Some(notify_delete) = self.notify_delete {
            config.notify_delete = notify_delete;
        }
        if let Some(send_last_published_item) = self.send_last_published_item {
            config.send_last_published_item = send_last_published_item;
        }
        if let Some(roster_groups_allowed) = &self.roster_groups_allowed {
            config.roster_groups_allowed = roster_groups_allowed.clone();
        }
        if let Some(item_expire) = self.item_expire {
            config.item_expire = item_expire;
        }
        config
    }
}

impl NodeConfigPatch {
    /// Whether every field of this patch, read as a XEP-0060 §7.1.5
    /// publish-options precondition, holds for `config`, the configuration of
    /// the PEP node `node`.
    ///
    /// `pubsub#max_items=max` is met by the largest item count the service
    /// allows the node ([`NodeConfig::max_items_ceiling`]).
    #[must_use]
    pub fn met_by(&self, node: &str, config: &NodeConfig) -> bool {
        self.access_model.is_none_or(|v| v == config.access_model)
            && self.publish_model.is_none_or(|v| v == config.publish_model)
            && self.node_type.is_none_or(|v| Some(v) == config.node_type)
            && self.max_items.is_none_or(|v| {
                v == config.max_items
                    || (v == u32::MAX && config.max_items == NodeConfig::max_items_ceiling(node))
            })
            && self.persist_items.is_none_or(|v| v == config.persist_items)
            && self
                .deliver_payloads
                .is_none_or(|v| v == config.deliver_payloads)
            && self
                .notify_retract
                .is_none_or(|v| v == config.notify_retract)
            && self.notify_delete.is_none_or(|v| v == config.notify_delete)
            && self
                .send_last_published_item
                .is_none_or(|v| v == config.send_last_published_item)
            && self.roster_groups_allowed.as_ref().is_none_or(|groups| {
                groups.len() == config.roster_groups_allowed.len()
                    && groups
                        .iter()
                        .all(|group| config.roster_groups_allowed.contains(group))
            })
            && self.item_expire.is_none_or(|v| v == config.item_expire)
    }

    /// Apply this patch to `base`, resolving `pubsub#max_items=max` to the
    /// node's [`NodeConfig::max_items_ceiling`].
    #[must_use]
    pub fn apply_for_node(&self, node: &str, base: NodeConfig) -> NodeConfig {
        let mut patch = self.clone();
        if patch.max_items == Some(u32::MAX) {
            patch.max_items = Some(NodeConfig::max_items_ceiling(node));
        }
        patch.apply_to(base)
    }
}

impl Default for NodeConfig {
    fn default() -> Self {
        Self::pep_default()
    }
}

impl NodeConfig {
    /// XEP-0503 configuration for a public Space node.
    #[must_use]
    pub fn spaces_public() -> Self {
        Self {
            access_model: AccessModel::Open,
            publish_model: PublishModel::Publishers,
            node_type: Some(PubSubNodeType::Space),
            max_items: u32::MAX,
            persist_items: true,
            deliver_payloads: true,
            notify_retract: true,
            notify_delete: true,
            send_last_published_item: SendLastPublishedItem::OnSub,
            roster_groups_allowed: Vec::new(),
            item_expire: None,
        }
    }

    /// Configuration for the XEP-0472 community social-feed node.
    ///
    /// Open on both axes: anyone may subscribe/read (`access_model:
    /// Open`) AND any authenticated entity may publish (`publish_model:
    /// Open`, XEP-0060 §7.1.4). This makes the global feed
    /// member-postable, matching XEP-0472 §"Replying to a Post"
    /// ("Anyone can publish a post" to a shared feed node). The publish
    /// handler still requires an authenticated session and rejects
    /// outcasts via `can_publish`. Distinct from `spaces_public()`
    /// (Publisher publish-model) which the owner-only stories and
    /// calendar nodes keep.
    ///
    /// XEP-0472 §"Base profile" says `pubsub#send_last_published_item`
    /// SHOULD be `never`, which this node follows. It also says
    /// `pubsub#deliver_payloads` SHOULD be `false`; Waddle deliberately keeps
    /// `true` (a permitted SHOULD deviation) because the feed UI renders
    /// notifications straight from the event payload instead of issuing a
    /// follow-up items query per post.
    #[must_use]
    pub fn community_feed() -> Self {
        Self {
            access_model: AccessModel::Open,
            publish_model: PublishModel::Open,
            node_type: Some(PubSubNodeType::PubsubSocialFeed),
            max_items: u32::MAX,
            persist_items: true,
            deliver_payloads: true,
            notify_retract: true,
            notify_delete: true,
            send_last_published_item: SendLastPublishedItem::Never,
            roster_groups_allowed: Vec::new(),
            item_expire: None,
        }
    }

    /// Defaults for the XEP-0501 Pubsub Stories PEP node.
    ///
    /// XEP-0501 §"Pubsub Node Configuration": the node bases its
    /// configuration on the XEP-0472 base profile (`notify_retract=true`,
    /// `max_items=max`, `persist_items=true`, `send_last_published_item`
    /// `never`, `deliver_payloads=false`) and sets `pubsub#type` to the
    /// stories type, `pubsub#access_model` to `presence` and
    /// `pubsub#item_expire` to 24 hours (86400).
    #[must_use]
    pub fn pep_stories() -> Self {
        Self {
            access_model: AccessModel::Presence,
            publish_model: PublishModel::Publishers,
            node_type: Some(PubSubNodeType::PubsubSocialFeedStories),
            max_items: u32::MAX,
            persist_items: true,
            deliver_payloads: false,
            notify_retract: true,
            notify_delete: true,
            send_last_published_item: SendLastPublishedItem::Never,
            roster_groups_allowed: Vec::new(),
            item_expire: Some(crate::xep0501::STORIES_ITEM_EXPIRE_SECS),
        }
    }

    /// Configuration for the community calendar node: open to read, and
    /// open to publish so any member creates an event (the service keeps
    /// changing an event to its organiser and community owners). It is not
    /// a Space, so it carries no Space `pubsub#type`.
    #[must_use]
    pub fn community_calendar() -> Self {
        Self {
            node_type: None,
            publish_model: PublishModel::Open,
            ..Self::spaces_public()
        }
    }

    /// XEP-0503 configuration for a private Space node.
    #[must_use]
    pub fn spaces_private() -> Self {
        Self {
            access_model: AccessModel::Whitelist,
            publish_model: PublishModel::Publishers,
            node_type: Some(PubSubNodeType::Space),
            max_items: u32::MAX,
            persist_items: true,
            deliver_payloads: true,
            notify_retract: true,
            notify_delete: true,
            send_last_published_item: SendLastPublishedItem::OnSub,
            roster_groups_allowed: Vec::new(),
            item_expire: None,
        }
    }

    /// The largest `pubsub#max_items` the service allows the PEP node `node`:
    /// the bookmark-style nodes are capped at [`PEP_BOOKMARK_MAX_ITEMS`], every
    /// other node is unbounded.
    #[must_use]
    pub fn max_items_ceiling(node: &str) -> u32 {
        if node == super::pep::PEP_NODE_BOOKMARKS
            || node == super::pep::PEP_NODE_WADDLE_DM_BOOKMARKS
            || node == super::pep::PEP_NODE_WADDLE_JOINED_SPACES
        {
            PEP_BOOKMARK_MAX_ITEMS
        } else {
            u32::MAX
        }
    }

    /// Default configuration for PEP nodes.
    #[must_use]
    pub fn pep_default() -> Self {
        Self {
            access_model: AccessModel::Presence,
            publish_model: PublishModel::Publishers,
            node_type: None,
            max_items: 1,
            persist_items: true,
            deliver_payloads: true,
            notify_retract: true,
            notify_delete: true,
            send_last_published_item: SendLastPublishedItem::OnSubAndPresence,
            roster_groups_allowed: Vec::new(),
            item_expire: None,
        }
    }

    /// Default configuration for a concrete PEP node.
    #[must_use]
    pub fn pep_for_node(node: &str) -> Self {
        let mut config = Self::pep_default();
        if node == super::pep::PEP_NODE_BOOKMARKS {
            config.max_items = PEP_BOOKMARK_MAX_ITEMS;
            config = config.normalize_xep0402_bookmarks();
        } else if node == super::pep::PEP_NODE_MDS_DISPLAYED {
            config = Self::mds_displayed();
        } else if node == super::pep::PEP_NODE_STICKERS {
            config = Self::stickers_defaults();
        } else if node == super::pep::PEP_NODE_VCARD4 {
            config = Self::vcard4_defaults();
        } else if node == super::pep::PEP_NODE_CONTACTS {
            config = Self::contacts_defaults();
        } else if node == super::pep::PEP_NODE_AVATAR_DATA
            || node == super::pep::PEP_NODE_AVATAR_METADATA
        {
            config = Self::avatar_defaults();
        } else if node == super::pep::PEP_NODE_WADDLE_DND {
            config = Self::waddle_dnd_defaults();
        } else if node == super::pep::PEP_NODE_WADDLE_DM_BOOKMARKS {
            config = Self::waddle_dm_bookmarks_defaults();
        } else if node == super::pep::PEP_NODE_WADDLE_JOINED_SPACES {
            config = Self::waddle_joined_spaces_defaults();
        } else if node == PEP_NODE_WADDLE_STATUS_PREFERENCE {
            config = Self::waddle_status_preference_defaults();
        } else if node == PEP_NODE_WADDLE_STORY_READS {
            config = Self::waddle_story_reads_defaults();
        } else if node == crate::xep0501::PUBSUB_NODE_STORIES {
            config = Self::pep_stories();
        } else if node == super::pep::PEP_NODE_MICROBLOG {
            config = Self::microblog_defaults();
        }
        config
    }

    /// Whether a node's access model is pinned to `whitelist` by its
    /// well-known PEP defaults (issue #1094).
    ///
    /// Fan-out privacy is derived from the persisted `access_model`,
    /// so nodes whose well-known default is `whitelist` must never be
    /// stored with anything weaker — neither via an owner
    /// configure-set nor as a legacy row created before the default
    /// existed. Consumers use this single predicate for both the
    /// configure-time clamp and the read-time backfill so the pin set
    /// always tracks the `pep_for_node` table and never becomes a
    /// second hand-maintained node-name list.
    #[must_use]
    pub fn pins_whitelist_access(node: &str) -> bool {
        Self::pep_for_node(node).access_model == AccessModel::Whitelist
    }

    /// Defaults for the XEP-0277 microblog PEP node.
    ///
    /// XEP-0277 §"Microblog node configuration": `pubsub#notify_retract`
    /// MUST be true, `pubsub#max_items` SHOULD be increased from the default,
    /// and `pubsub#send_last_published_item` SHOULD be `never`. The node keeps
    /// every post (`max`), like the XEP-0472 base profile it builds on.
    #[must_use]
    pub fn microblog_defaults() -> Self {
        Self {
            max_items: u32::MAX,
            notify_retract: true,
            send_last_published_item: SendLastPublishedItem::Never,
            ..Self::pep_default()
        }
    }

    /// Defaults for the Waddle story-reads PEP node.
    ///
    /// The single `current` item is the user's private story read-state
    /// (which stories they have seen, and when) — no roster contact may
    /// read it. The wasm client requests exactly this shape via
    /// publish-options, but publish-options are not enforced at the
    /// server's Publish arm, so the auto-create default MUST already be
    /// `whitelist` + `never`: with the generic `pep_default()`
    /// (`access_model = presence`) the access_model-derived fan-out
    /// gate (issue #1094) would let the XEP-0163 §3 roster pass deliver
    /// read-state to any contact advertising
    /// `urn:waddle:story:reads:0+notify`.
    ///
    /// `notify_retract` / `notify_delete` are `false` because the
    /// server does not emit those events for this node; read-state
    /// changes are always republishes of the `current` item.
    #[must_use]
    pub fn waddle_story_reads_defaults() -> Self {
        Self {
            access_model: AccessModel::Whitelist,
            publish_model: PublishModel::Publishers,
            node_type: None,
            max_items: 1,
            persist_items: true,
            deliver_payloads: true,
            notify_retract: false,
            notify_delete: false,
            send_last_published_item: SendLastPublishedItem::Never,
            roster_groups_allowed: Vec::new(),
            item_expire: None,
        }
    }

    /// Defaults for the Waddle status-preference PEP node (ADR-010
    /// Phase 4).
    ///
    /// The synced manual-status payload is owner-only private state: it
    /// follows the user across their own resources but no roster contact
    /// needs to read it (contacts see only the resulting `<show>` on the
    /// normal presence broadcast). Force `whitelist` access and `never`
    /// send-last-published so a fresh roster subscription never receives
    /// it; the user's own resources read it via `<items/>` GET on connect
    /// and adopt live changes via the XEP-0163 §3.4 self fan-out.
    /// `max_items = 1` keeps the node single-slot (`id = current`).
    ///
    /// `notify_retract` / `notify_delete` are `false` because the server
    /// does not emit the XEP-0060 §7.2.2 / §9.1.5 retract/delete events
    /// on the wire — advertising them as `true` would lie to subscribers,
    /// and reset is published as an explicit `mode='automatic'` item
    /// rather than a retract precisely so it fans out as a publish.
    #[must_use]
    pub fn waddle_status_preference_defaults() -> Self {
        Self {
            access_model: AccessModel::Whitelist,
            publish_model: PublishModel::Publishers,
            node_type: None,
            max_items: 1,
            persist_items: true,
            deliver_payloads: true,
            notify_retract: false,
            notify_delete: false,
            send_last_published_item: SendLastPublishedItem::Never,
            roster_groups_allowed: Vec::new(),
            item_expire: None,
        }
    }

    /// Defaults for the Waddle DM-bookmarks PEP node (issue #720).
    ///
    /// The DM notification-settings carrier hosts one official
    /// XEP-0492 `<notify>` per direct-chat contact, keyed by the
    /// contact's bare JID. Like the XEP-0402 MUC bookmarks node, it
    /// holds many persistent items, so it shares that node's bounded
    /// cap (`PEP_BOOKMARK_MAX_ITEMS`). The cap is deliberate anti-DoS
    /// parity with the bookmarks node: an unbounded `max_items` would
    /// disable eviction entirely (see `enforce_max_items_in_write`), letting
    /// an authenticated client grow its own DM node without limit. The
    /// cap is far larger than any realistic per-contact override count
    /// while still finite. The authoritative consumer is the
    /// server-side projection consulted at the T1 push gate — no roster
    /// contact needs to read this node. Force `whitelist` access and
    /// `never` send-last-published so a fresh roster subscription does
    /// NOT receive the user's per-contact notification overrides.
    ///
    /// `notify_retract` / `notify_delete` are `false` because the
    /// server does not currently emit the XEP-0060 §7.2.2 / §9.1.5
    /// retract/delete events on the wire — advertising them as `true`
    /// would lie to subscribers. The user's other resources resync via
    /// `<items/>` GET on resume, not via retract fanout.
    #[must_use]
    pub fn waddle_dm_bookmarks_defaults() -> Self {
        Self {
            access_model: AccessModel::Whitelist,
            publish_model: PublishModel::Publishers,
            node_type: None,
            max_items: PEP_BOOKMARK_MAX_ITEMS,
            persist_items: true,
            deliver_payloads: true,
            notify_retract: false,
            notify_delete: false,
            send_last_published_item: SendLastPublishedItem::Never,
            roster_groups_allowed: Vec::new(),
            item_expire: None,
        }
    }

    /// Defaults for the Waddle joined-spaces PEP node.
    ///
    /// XEP-0223 private storage of the user's list of Spaces on other
    /// servers: one persistent item per Space, read by the owner's own
    /// resources only. `whitelist` keeps it off the roster fan-out
    /// (issue #1094) and from non-owner item reads; `never` keeps a new
    /// subscription from receiving it. Like the bookmarks node it holds
    /// many items under the same finite anti-DoS cap
    /// (`PEP_BOOKMARK_MAX_ITEMS`), so one Space never evicts another and
    /// eviction still bounds the node. Retractions notify the owner's
    /// other resources, as XEP-0402 retractions do.
    #[must_use]
    pub fn waddle_joined_spaces_defaults() -> Self {
        Self {
            access_model: AccessModel::Whitelist,
            publish_model: PublishModel::Publishers,
            node_type: None,
            max_items: PEP_BOOKMARK_MAX_ITEMS,
            persist_items: true,
            deliver_payloads: true,
            notify_retract: true,
            notify_delete: true,
            send_last_published_item: SendLastPublishedItem::Never,
            roster_groups_allowed: Vec::new(),
            item_expire: None,
        }
    }

    /// Defaults for the Waddle DND PEP node (issue #367).
    ///
    /// The payload contains personally-identifying schedule data
    /// (timezone, sleep hours, snooze deadlines). The authoritative
    /// consumer is the server-side projection consulted at the T1
    /// push gate — no roster contact needs to read this node. Force
    /// `whitelist` access and `never` send-last-published so a fresh
    /// roster subscription does NOT receive the user's DND state.
    /// `max_items = 1` keeps the node single-slot (the PEP idiom for
    /// single-item nodes is `id = current`).
    ///
    /// `notify_retract` / `notify_delete` are set to `false` because
    /// the server does not currently emit the XEP-0060 §7.2.2 /
    /// §9.1.5 retract/delete events on the wire — advertising them
    /// as `true` would lie to subscribers. Bob's other resources
    /// resync DND state via `<items/>` GET on resume, not via
    /// retract fanout. See PR #759 / round-6 XMPP-conformance review.
    #[must_use]
    pub fn waddle_dnd_defaults() -> Self {
        Self {
            access_model: AccessModel::Whitelist,
            publish_model: PublishModel::Publishers,
            node_type: None,
            max_items: 1,
            persist_items: true,
            deliver_payloads: true,
            notify_retract: false,
            notify_delete: false,
            send_last_published_item: SendLastPublishedItem::Never,
            roster_groups_allowed: Vec::new(),
            item_expire: None,
        }
    }

    /// XEP-0449 sticker-pack PEP node defaults.
    ///
    /// One pubsub item per sticker pack (item id = the pack id derived
    /// from the pack hash), so the node needs many persistent items —
    /// but a FINITE cap, not `u32::MAX`: an unbounded `max_items`
    /// disables eviction entirely (see `enforce_max_items_in_write`), letting
    /// an authenticated client grow its own sticker node without limit.
    /// It shares the XEP-0402 bookmarks node's `PEP_BOOKMARK_MAX_ITEMS`
    /// anti-DoS cap, which is far larger than any realistic pack
    /// collection while still finite.
    ///
    /// `access_model = open` per XEP-0449 ("The pubsub node's access
    /// model SHOULD be set to 'open', so that other users can fetch
    /// sticker packs"). `send_last_published_item = never`: peers fetch
    /// packs on demand via `<items/>` GET; a multi-kilobyte pack payload
    /// must not ride the roster presence fan-out. `notify_retract` /
    /// `notify_delete` are `false` because the server does not emit the
    /// XEP-0060 §7.2.2 / §9.1.5 retract/delete events on the wire —
    /// advertising them as `true` would lie to subscribers; the user's
    /// other resources resync packs via `<items/>` GET.
    #[must_use]
    pub fn stickers_defaults() -> Self {
        Self {
            access_model: AccessModel::Open,
            publish_model: PublishModel::Publishers,
            node_type: None,
            max_items: PEP_BOOKMARK_MAX_ITEMS,
            persist_items: true,
            deliver_payloads: true,
            notify_retract: false,
            notify_delete: false,
            send_last_published_item: SendLastPublishedItem::Never,
            roster_groups_allowed: Vec::new(),
            item_expire: None,
        }
    }

    /// XEP-0292 §6.1 vCard4 PEP node defaults.
    ///
    /// XEP-0292 §6.1 pins `open` as the canonical access model for the
    /// `urn:xmpp:vcard4` node so any peer (roster relationship or not)
    /// can resolve a user's published vCard4. `max_items = 1` keeps the
    /// node single-slot so each publish replaces the prior one rather
    /// than growing an unbounded item history — matching the
    /// OIDC-managed publisher in `waddle-server::profile::publish`.
    #[must_use]
    pub fn vcard4_defaults() -> Self {
        Self {
            access_model: AccessModel::Open,
            max_items: 1,
            ..Self::pep_default()
        }
    }

    /// XEP-0292 §5 private contacts PEP node (`urn:xmpp:contacts`) defaults.
    ///
    /// "this node MUST have an access type of \"whitelist\" by default"
    /// (xep-0292.xml:390). One item per contact (ItemID = the contact's
    /// bare JID), so the node must retain many items, under the same
    /// finite anti-DoS cap as the bookmarks node. `never` keeps a new
    /// subscription from receiving the contact list; `whitelist` keeps it
    /// off the roster `+notify` fan-out and from non-owner reads.
    #[must_use]
    pub fn contacts_defaults() -> Self {
        Self {
            access_model: AccessModel::Whitelist,
            max_items: PEP_BOOKMARK_MAX_ITEMS,
            send_last_published_item: SendLastPublishedItem::Never,
            roster_groups_allowed: Vec::new(),
            item_expire: None,
            ..Self::pep_default()
        }
    }

    /// XEP-0084 user avatar (`urn:xmpp:avatar:data` / `:metadata`) PEP
    /// node defaults.
    ///
    /// XEP-0084 leaves the access model to the service. Waddle policy is
    /// `open`, the shape clients request via publish-options (which the
    /// Publish arm does not enforce), because peers who share only a room
    /// with the owner must resolve the avatar. `max_items = 1` so a new
    /// avatar replaces the previous one.
    #[must_use]
    pub fn avatar_defaults() -> Self {
        Self {
            access_model: AccessModel::Open,
            max_items: 1,
            ..Self::pep_default()
        }
    }

    /// Whether a stored config for a well-known PEP node should be
    /// rewritten, to the config [`Self::reconciled_for_node`] returns.
    #[must_use]
    pub fn needs_reconcile(node: &str, existing: &Self) -> bool {
        Self::reconciled_for_node(node, existing).is_some()
    }

    /// The config a stored well-known PEP node config is rewritten to, or
    /// `None` when it already conforms.
    ///
    /// - Avatar nodes: never. They are created canonical, and legacy
    ///   Presence avatar nodes are repaired by the storage's atomic
    ///   `repair_legacy_avatar_node`, which respects owner choices.
    /// - `urn:waddle:joined-spaces:0`: the stored config with the node's
    ///   privacy and durability invariants forced onto it
    ///   ([`Self::normalize_waddle_joined_spaces`]), only when that
    ///   changes it. An owner's permitted choices, such as a `max_items`
    ///   within `2..=PEP_BOOKMARK_MAX_ITEMS`, are kept.
    /// - Any other node: [`Self::pep_for_node`], when the stored config
    ///   differs from it.
    #[must_use]
    pub fn reconciled_for_node(node: &str, existing: &Self) -> Option<Self> {
        if node == super::pep::PEP_NODE_AVATAR_DATA || node == super::pep::PEP_NODE_AVATAR_METADATA
        {
            return None;
        }
        let reconciled = if node == super::pep::PEP_NODE_WADDLE_JOINED_SPACES {
            existing.clone().normalize_waddle_joined_spaces()
        } else {
            Self::pep_for_node(node)
        };
        (*existing != reconciled).then_some(reconciled)
    }

    /// XEP-0490 §3 Message Displayed Synchronization node defaults.
    ///
    /// The XEP mandates the publishing client send these as
    /// publish-options preconditions:
    ///   - `pubsub#persist_items=true`
    ///   - `pubsub#max_items=max`
    ///   - `pubsub#access_model=whitelist`
    ///   - `pubsub#send_last_published_item=never`
    ///
    /// We bake these into the well-known node defaults so auto-create
    /// matches the spec even when a publish carries no publish-options. `max=max` maps to `u32::MAX`.
    #[must_use]
    pub fn mds_displayed() -> Self {
        Self {
            access_model: AccessModel::Whitelist,
            publish_model: PublishModel::Publishers,
            node_type: None,
            max_items: u32::MAX,
            persist_items: true,
            deliver_payloads: true,
            notify_retract: true,
            notify_delete: true,
            send_last_published_item: SendLastPublishedItem::Never,
            roster_groups_allowed: Vec::new(),
            item_expire: None,
        }
    }

    /// Force XEP-0402 bookmark privacy and durability invariants onto a config.
    #[must_use]
    pub fn normalize_xep0402_bookmarks(mut self) -> Self {
        self.access_model = AccessModel::Whitelist;
        self.publish_model = PublishModel::Publishers;
        if self.max_items == 0 || self.max_items > PEP_BOOKMARK_MAX_ITEMS {
            self.max_items = PEP_BOOKMARK_MAX_ITEMS;
        }
        self.persist_items = true;
        self.send_last_published_item = SendLastPublishedItem::Never;
        self
    }

    /// Force the `urn:waddle:dm-bookmarks:0` privacy and durability
    /// invariants onto a config.
    ///
    /// Applied on every owner reconfigure (not just auto-create) so the
    /// anti-DoS `max_items` cap and the whitelist/send-last privacy of the
    /// DM carrier cannot be reverted via `pubsub#owner` configure — full
    /// parity with [`Self::normalize_xep0402_bookmarks`] on the sibling
    /// MUC node. Without this, an owner could set `max_items=max`,
    /// re-disabling eviction, or `access_model=open`, leaking which
    /// contacts they have muted.
    #[must_use]
    pub fn normalize_waddle_dm_bookmarks(mut self) -> Self {
        self.access_model = AccessModel::Whitelist;
        self.publish_model = PublishModel::Publishers;
        if self.max_items == 0 || self.max_items > PEP_BOOKMARK_MAX_ITEMS {
            self.max_items = PEP_BOOKMARK_MAX_ITEMS;
        }
        self.persist_items = true;
        self.send_last_published_item = SendLastPublishedItem::Never;
        self
    }

    /// Force the `urn:waddle:joined-spaces:0` privacy and durability
    /// invariants onto a config.
    ///
    /// Applied on every owner reconfigure, whatever the client submits
    /// (XEP-0223 publish-options or a `pubsub#owner` configure form): the
    /// list of Spaces an account reads must never become readable by its
    /// contacts, lose its items to a single-item cap, or grow without a
    /// bound.
    #[must_use]
    pub fn normalize_waddle_joined_spaces(mut self) -> Self {
        self.access_model = AccessModel::Whitelist;
        self.publish_model = PublishModel::Publishers;
        if self.max_items <= 1 || self.max_items > PEP_BOOKMARK_MAX_ITEMS {
            self.max_items = PEP_BOOKMARK_MAX_ITEMS;
        }
        self.persist_items = true;
        self.send_last_published_item = SendLastPublishedItem::Never;
        self
    }

    /// Configuration for a public node.
    #[must_use]
    pub fn public() -> Self {
        Self {
            access_model: AccessModel::Open,
            publish_model: PublishModel::Publishers,
            node_type: None,
            max_items: 10,
            persist_items: true,
            deliver_payloads: true,
            notify_retract: true,
            notify_delete: true,
            send_last_published_item: SendLastPublishedItem::OnSub,
            roster_groups_allowed: Vec::new(),
            item_expire: None,
        }
    }

    /// Configuration for a whitelist-only node.
    #[must_use]
    pub fn whitelist() -> Self {
        Self {
            access_model: AccessModel::Whitelist,
            publish_model: PublishModel::Publishers,
            node_type: None,
            max_items: 10,
            persist_items: true,
            deliver_payloads: true,
            notify_retract: true,
            notify_delete: true,
            send_last_published_item: SendLastPublishedItem::OnSub,
            roster_groups_allowed: Vec::new(),
            item_expire: None,
        }
    }

    /// XEP-0357 Push Service node defaults.
    ///
    /// A Push Service node is a delivery target, not a subscriber-visible feed:
    /// use the XEP-0357 recommended whitelist access model and publisher-gated
    /// writes, keep only a bounded durable item trail, and never replay the last
    /// push notification to subscribers.
    #[must_use]
    pub fn push_service() -> Self {
        Self {
            access_model: AccessModel::Whitelist,
            publish_model: PublishModel::Publishers,
            node_type: None,
            max_items: 10_000,
            persist_items: true,
            deliver_payloads: false,
            notify_retract: false,
            notify_delete: false,
            send_last_published_item: SendLastPublishedItem::Never,
            roster_groups_allowed: Vec::new(),
            item_expire: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn access_model_round_trips() {
        assert_eq!("open".parse::<AccessModel>(), Ok(AccessModel::Open));
        assert_eq!("presence".parse::<AccessModel>(), Ok(AccessModel::Presence));
        assert_eq!(AccessModel::Whitelist.to_string(), "whitelist");
    }

    #[test]
    fn publish_model_round_trips() {
        assert_eq!(
            "publishers".parse::<PublishModel>(),
            Ok(PublishModel::Publishers)
        );
        assert_eq!(PublishModel::Open.to_string(), "open");
    }

    #[test]
    fn pubsub_node_type_round_trips() {
        assert_eq!(
            crate::xep0472::NS_SOCIAL_FEED.parse::<PubSubNodeType>(),
            Ok(PubSubNodeType::PubsubSocialFeed)
        );
        assert_eq!(
            PubSubNodeType::PubsubSocialFeedStories.to_string(),
            crate::xep0501::NS_STORIES
        );
    }

    #[test]
    fn community_feed_is_open_read_and_open_publish() {
        let config = NodeConfig::community_feed();
        assert_eq!(config.access_model, AccessModel::Open);
        assert_eq!(config.publish_model, PublishModel::Open);
        assert_eq!(config.node_type, Some(PubSubNodeType::PubsubSocialFeed));
        assert!(config.persist_items);
        assert!(config.deliver_payloads);
        assert_eq!(config.max_items, u32::MAX);
        assert!(config.notify_retract);
        assert_eq!(
            config.send_last_published_item,
            SendLastPublishedItem::Never
        );
        // Differs from spaces_public() only on publish-model: the feed
        // is member-postable, spaces nodes are Publisher-gated.
        assert_eq!(
            NodeConfig::spaces_public().publish_model,
            PublishModel::Publishers
        );
    }

    #[test]
    fn microblog_node_follows_the_xep0277_recommendations() {
        let config = NodeConfig::pep_for_node(super::super::pep::PEP_NODE_MICROBLOG);
        assert_eq!(config, NodeConfig::microblog_defaults());
        assert!(config.notify_retract);
        assert_eq!(config.max_items, u32::MAX);
        assert_ne!(config.max_items, NodeConfig::pep_default().max_items);
        assert_eq!(
            config.send_last_published_item,
            SendLastPublishedItem::Never
        );
        assert_eq!(config.access_model, AccessModel::Presence);
    }

    #[test]
    fn pep_stories_follow_the_xep0501_profile() {
        let config = NodeConfig::pep_for_node(crate::xep0501::PUBSUB_NODE_STORIES);
        assert_eq!(config, NodeConfig::pep_stories());
        assert_eq!(
            config.node_type,
            Some(PubSubNodeType::PubsubSocialFeedStories)
        );
        assert_eq!(config.access_model, AccessModel::Presence);
        assert_eq!(config.item_expire, Some(86_400));
        assert_eq!(config.max_items, u32::MAX);
        assert!(config.persist_items && config.notify_retract);
        assert_eq!(
            config.send_last_published_item,
            SendLastPublishedItem::Never
        );
    }

    #[test]
    fn node_config_defaults_match_pep() {
        let config = NodeConfig::default();
        assert_eq!(config, NodeConfig::pep_default());
        assert_eq!(config.max_items, 1);
        assert!(config.persist_items);
    }

    #[test]
    fn bookmarks_pep_config_keeps_multiple_private_items() {
        let config = NodeConfig::pep_for_node(super::super::pep::PEP_NODE_BOOKMARKS);
        assert_eq!(config.access_model, AccessModel::Whitelist);
        assert_eq!(config.publish_model, PublishModel::Publishers);
        assert_eq!(config.max_items, PEP_BOOKMARK_MAX_ITEMS);
        assert!(config.persist_items);
        assert_eq!(
            config.send_last_published_item,
            SendLastPublishedItem::Never
        );
    }

    #[test]
    fn bookmarks_normalization_preserves_bounded_retention() {
        let mut config = NodeConfig::spaces_public();
        config.max_items = 10;

        let normalized = config.normalize_xep0402_bookmarks();

        assert_eq!(normalized.access_model, AccessModel::Whitelist);
        assert_eq!(normalized.publish_model, PublishModel::Publishers);
        assert_eq!(normalized.max_items, 10);
        assert!(normalized.persist_items);
        assert_eq!(
            normalized.send_last_published_item,
            SendLastPublishedItem::Never
        );
    }

    #[test]
    fn joined_spaces_pep_config_is_private_with_bounded_multi_item_retention() {
        let config = NodeConfig::pep_for_node(super::super::pep::PEP_NODE_WADDLE_JOINED_SPACES);
        assert_eq!(config, NodeConfig::waddle_joined_spaces_defaults());
        assert_eq!(config.access_model, AccessModel::Whitelist);
        assert_eq!(config.publish_model, PublishModel::Publishers);
        assert_eq!(config.max_items, PEP_BOOKMARK_MAX_ITEMS);
        assert!(config.persist_items);
        assert_eq!(
            config.send_last_published_item,
            SendLastPublishedItem::Never
        );
        assert!(NodeConfig::pins_whitelist_access(
            super::super::pep::PEP_NODE_WADDLE_JOINED_SPACES
        ));
    }

    #[test]
    fn joined_spaces_normalization_restores_privacy_and_bounds() {
        let mut opened = NodeConfig::spaces_public();
        opened.access_model = AccessModel::Open;
        opened.publish_model = PublishModel::Open;
        opened.max_items = u32::MAX;
        opened.persist_items = false;
        opened.send_last_published_item = SendLastPublishedItem::OnSubAndPresence;

        let normalized = opened.normalize_waddle_joined_spaces();

        assert_eq!(normalized.access_model, AccessModel::Whitelist);
        assert_eq!(normalized.publish_model, PublishModel::Publishers);
        assert_eq!(normalized.max_items, PEP_BOOKMARK_MAX_ITEMS);
        assert!(normalized.persist_items);
        assert_eq!(
            normalized.send_last_published_item,
            SendLastPublishedItem::Never
        );

        let mut single = NodeConfig::pep_default();
        single.max_items = 1;
        assert_eq!(
            single.normalize_waddle_joined_spaces().max_items,
            PEP_BOOKMARK_MAX_ITEMS
        );

        let mut bounded = NodeConfig::waddle_joined_spaces_defaults();
        bounded.max_items = 64;
        assert_eq!(bounded.normalize_waddle_joined_spaces().max_items, 64);
    }

    #[test]
    fn joined_spaces_reconcile_keeps_permitted_owner_choices() {
        let node = super::super::pep::PEP_NODE_WADDLE_JOINED_SPACES;

        let defaults = NodeConfig::waddle_joined_spaces_defaults();
        assert!(!NodeConfig::needs_reconcile(node, &defaults));
        assert_eq!(NodeConfig::reconciled_for_node(node, &defaults), None);

        let mut owner_bounded = NodeConfig::waddle_joined_spaces_defaults();
        owner_bounded.max_items = 64;
        owner_bounded.notify_retract = false;
        assert!(!NodeConfig::needs_reconcile(node, &owner_bounded));
        assert_eq!(NodeConfig::reconciled_for_node(node, &owner_bounded), None);

        let mut opened = owner_bounded.clone();
        opened.access_model = AccessModel::Open;
        opened.send_last_published_item = SendLastPublishedItem::OnSubAndPresence;
        assert!(NodeConfig::needs_reconcile(node, &opened));
        let reconciled =
            NodeConfig::reconciled_for_node(node, &opened).expect("an opened node is reconciled");
        assert_eq!(reconciled, owner_bounded);

        let mut single = NodeConfig::waddle_joined_spaces_defaults();
        single.max_items = 1;
        assert_eq!(
            NodeConfig::reconciled_for_node(node, &single).map(|config| config.max_items),
            Some(PEP_BOOKMARK_MAX_ITEMS)
        );
    }

    #[test]
    fn other_well_known_nodes_reconcile_to_their_defaults() {
        let node = super::super::pep::PEP_NODE_WADDLE_DND;
        let mut diverged = NodeConfig::pep_for_node(node);
        diverged.max_items = 64;
        assert_eq!(
            NodeConfig::reconciled_for_node(node, &diverged),
            Some(NodeConfig::pep_for_node(node))
        );
        assert_eq!(
            NodeConfig::reconciled_for_node(super::super::pep::PEP_NODE_AVATAR_DATA, &diverged),
            None
        );
    }

    #[test]
    fn spaces_configs_do_not_inherit_pep_single_item_retention() {
        let public = NodeConfig::spaces_public();
        assert_eq!(public.access_model, AccessModel::Open);
        assert_eq!(public.max_items, u32::MAX);
        assert!(public.persist_items);
        assert!(public.notify_retract);

        let private = NodeConfig::spaces_private();
        assert_eq!(private.access_model, AccessModel::Whitelist);
        assert_eq!(private.max_items, u32::MAX);
        assert!(private.persist_items);
        assert!(private.notify_retract);
    }

    #[test]
    fn stickers_pep_config_is_open_with_bounded_retention() {
        // XEP-0449: the auto-create path on a publish to
        // `urn:xmpp:stickers:0` MUST land Open — with the generic
        // `pep_default()` (`access_model = presence`) non-roster peers
        // could never fetch a referenced pack even though the XEP says
        // the node SHOULD be open. One item per pack means many
        // persistent items, but with the finite bookmarks anti-DoS cap
        // so eviction still runs.
        let config = NodeConfig::pep_for_node(super::super::pep::PEP_NODE_STICKERS);
        assert_eq!(config.access_model, AccessModel::Open);
        assert_eq!(config.publish_model, PublishModel::Publishers);
        assert_eq!(config.max_items, PEP_BOOKMARK_MAX_ITEMS);
        assert_ne!(
            config.max_items,
            u32::MAX,
            "sticker node must NOT be unbounded — eviction would never run"
        );
        assert!(config.persist_items);
        assert!(config.deliver_payloads);
        assert!(!config.notify_retract);
        assert!(!config.notify_delete);
        assert_eq!(
            config.send_last_published_item,
            SendLastPublishedItem::Never
        );
    }

    #[test]
    fn stickers_defaults_helper_matches_pep_for_node() {
        // `stickers_defaults()` is the single source of truth the
        // publish-handler reconcile path compares existing-node configs
        // against, so `pep_for_node` MUST return the same value.
        assert_eq!(
            NodeConfig::pep_for_node(super::super::pep::PEP_NODE_STICKERS),
            NodeConfig::stickers_defaults()
        );
    }

    #[test]
    fn vcard4_pep_config_is_open_with_single_item_retention() {
        // XEP-0292 §6.1 canonical access model: `open`. The auto-create
        // path on a publish to `urn:xmpp:vcard4` MUST land Open, not
        // Presence — otherwise non-roster peers can't read the vCard
        // even though the XEP says the node is publicly readable.
        let config = NodeConfig::pep_for_node(super::super::pep::PEP_NODE_VCARD4);
        assert_eq!(config.access_model, AccessModel::Open);
        assert_eq!(config.publish_model, PublishModel::Publishers);
        assert_eq!(config.max_items, 1);
        assert!(config.persist_items);
    }

    #[test]
    fn contacts_pep_config_is_whitelist_with_many_items() {
        // XEP-0292 §5: urn:xmpp:contacts MUST default to whitelist and
        // holds one item per contact, so max_items must exceed 1.
        let config = NodeConfig::pep_for_node(super::super::pep::PEP_NODE_CONTACTS);
        assert_eq!(config, NodeConfig::contacts_defaults());
        assert_eq!(config.access_model, AccessModel::Whitelist);
        assert_eq!(config.max_items, PEP_BOOKMARK_MAX_ITEMS);
        assert!(config.persist_items);
        assert!(NodeConfig::pins_whitelist_access(
            super::super::pep::PEP_NODE_CONTACTS
        ));
    }

    #[test]
    fn vcard4_defaults_helper_matches_pep_for_node() {
        // Defence-in-depth: `vcard4_defaults()` is the single source of
        // truth that the publish-handler reconcile path will compare
        // existing-node configs against, so `pep_for_node` MUST return
        // the same value.
        assert_eq!(
            NodeConfig::pep_for_node(super::super::pep::PEP_NODE_VCARD4),
            NodeConfig::vcard4_defaults()
        );
    }

    #[test]
    fn waddle_dm_bookmarks_pep_config_is_whitelist_with_bounded_retention() {
        // The DM notification-settings carrier (#720) holds one item per
        // direct-chat contact, so it needs many persistent items — but a
        // FINITE cap, not `u32::MAX`. A `u32::MAX` cap would disable
        // `enforce_max_items_in_write` entirely, letting an authenticated client
        // grow its own DM node unbounded. It shares the XEP-0402 bookmarks
        // node's `PEP_BOOKMARK_MAX_ITEMS` anti-DoS cap. Like DND it must
        // stay off the roster fan-out (whitelist + send-last=never).
        let config = NodeConfig::pep_for_node(super::super::pep::PEP_NODE_WADDLE_DM_BOOKMARKS);
        assert_eq!(config.access_model, AccessModel::Whitelist);
        assert_eq!(config.publish_model, PublishModel::Publishers);
        assert_eq!(config.max_items, PEP_BOOKMARK_MAX_ITEMS);
        assert_ne!(
            config.max_items,
            u32::MAX,
            "DM node must NOT be unbounded — eviction would never run"
        );
        assert!(config.persist_items);
        assert!(!config.notify_retract);
        assert!(!config.notify_delete);
        assert_eq!(
            config.send_last_published_item,
            SendLastPublishedItem::Never
        );
    }

    #[test]
    fn waddle_dm_bookmarks_defaults_helper_matches_pep_for_node() {
        // `waddle_dm_bookmarks_defaults()` is the single source of truth
        // the publish-handler reconcile path compares existing-node
        // configs against, so `pep_for_node` MUST return the same value.
        assert_eq!(
            NodeConfig::pep_for_node(super::super::pep::PEP_NODE_WADDLE_DM_BOOKMARKS),
            NodeConfig::waddle_dm_bookmarks_defaults()
        );
    }

    #[test]
    fn waddle_status_preference_pep_config_is_single_slot_whitelist() {
        // The synced manual-status payload (ADR-010 Phase 4) is owner-only
        // private state — only the user's own resources read it, never
        // roster contacts — so it must stay off the roster fan-out
        // (whitelist + send-last=never), single-slot (`id = current`).
        let node = crate::waddle_status_preference::PEP_NODE_WADDLE_STATUS_PREFERENCE;
        let config = NodeConfig::pep_for_node(node);
        assert_eq!(config.access_model, AccessModel::Whitelist);
        assert_eq!(config.publish_model, PublishModel::Publishers);
        assert_eq!(config.max_items, 1);
        assert!(config.persist_items);
        assert!(config.deliver_payloads);
        assert!(!config.notify_retract);
        assert!(!config.notify_delete);
        assert_eq!(
            config.send_last_published_item,
            SendLastPublishedItem::Never
        );
    }

    #[test]
    fn waddle_status_preference_defaults_helper_matches_pep_for_node() {
        let node = crate::waddle_status_preference::PEP_NODE_WADDLE_STATUS_PREFERENCE;
        assert_eq!(
            NodeConfig::pep_for_node(node),
            NodeConfig::waddle_status_preference_defaults()
        );
    }

    #[test]
    fn push_service_config_matches_xep0357_delivery_target_defaults() {
        let config = NodeConfig::push_service();

        assert_eq!(config.access_model, AccessModel::Whitelist);
        assert_eq!(config.publish_model, PublishModel::Publishers);
        assert!(config.persist_items);
        assert!(!config.deliver_payloads);
        assert_eq!(
            config.send_last_published_item,
            SendLastPublishedItem::Never
        );
    }
}
