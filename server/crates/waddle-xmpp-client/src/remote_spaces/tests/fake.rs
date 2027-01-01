//! A fake server for the remote-space verbs: it answers the IQs a client
//! sends from state the test sets, and records every IQ and stanza.

use std::collections::BTreeMap;
use std::collections::HashSet;
use std::sync::{Arc, Mutex};

use jid::BareJid;
use minidom::rxml::NcName;
use minidom::Element;

use crate::discovery::{
    SpaceNode, BOOKMARKS_NS, CLIENT_NS, DATA_FORMS_NS, DISCO_INFO_NS, DISCO_ITEMS_NS, MUC_NS,
    PUBSUB_METADATA_FORM_TYPE, PUBSUB_NS, SPACES_NS,
};
use crate::error::{ClientError, ClientResult, StanzaError, StanzaErrorType};
use crate::push::CommandDriver;
use crate::remote_spaces::{
    FollowedRoom, FollowedSpace, FollowedSpaceStore, MemoryFollowedSpaceStore, RemoteSpaceDriver,
    RemoteSpaces, SpaceAddress,
};

pub(super) const ACCOUNT: &str = "alice@home.test";
pub(super) const REMOTE: &str = "remote.test";
pub(super) const SPACES: &str = "spaces.remote.test";
pub(super) const MUC: &str = "muc.remote.test";

pub(super) fn bare(jid: &str) -> BareJid {
    jid.parse().expect("test JID parses")
}

pub(super) fn node(name: &str) -> SpaceNode {
    SpaceNode::try_new(name).expect("node is not blank")
}

pub(super) fn space(name: &str) -> SpaceAddress {
    SpaceAddress {
        service: bare(SPACES),
        node: node(name),
    }
}

pub(super) fn room(jid: &str, name: Option<&str>) -> FollowedRoom {
    FollowedRoom {
        jid: bare(jid),
        name: name.map(str::to_owned),
    }
}

pub(super) fn el(name: &str, ns: &str, attrs: &[(&str, &str)], children: Vec<Element>) -> Element {
    let mut builder = Element::builder(name, ns);
    for (key, value) in attrs {
        builder = builder.attr(NcName::try_from(*key).expect("attribute name"), *value);
    }
    builder.append_all(children).build()
}

pub(super) fn stanza_error(condition: &str) -> ClientError {
    ClientError::StanzaError(StanzaError {
        error_type: StanzaErrorType::Cancel,
        condition: condition.to_owned(),
        text: None,
        application_condition: None,
    })
}

type ItemEntry = (String, Option<String>, Option<String>);
type RoomEntry = (String, Option<String>);
type SpaceSpec<'a> = (&'a str, &'a str, &'a [(&'a str, Option<&'a str>)]);

/// What the fake server knows.
#[derive(Default)]
pub(super) struct Server {
    /// `disco#items` answers keyed by (entity, node).
    pub items: BTreeMap<(String, Option<String>), Vec<ItemEntry>>,
    /// `disco#info` answers: identities (category, type), features, and
    /// pubsub meta-data fields.
    pub infos: BTreeMap<(String, Option<String>), Info>,
    /// Rooms each Space node lists: (room, name).
    pub spaces: BTreeMap<(String, String), Vec<RoomEntry>>,
    /// Space nodes whose items read fails.
    pub unreadable: HashSet<(String, String)>,
    /// The account's bookmarks: room, (name, autojoin, nick).
    pub bookmarks: BTreeMap<String, (Option<String>, bool, Option<String>)>,
    /// Subscriptions held: (service, node, subid).
    pub subscriptions: Vec<(String, String, String)>,
    /// The error condition an unsubscribe is answered with, if any.
    pub unsubscribe_error: Option<String>,
    /// The error condition a subscribe is answered with, if any.
    pub subscribe_error: Option<String>,
    /// The account's own server does not advertise publish-options (XEP-0223).
    pub account_without_publish_options: bool,
    /// Every IQ received, in order.
    pub iqs: Vec<Element>,
    /// Every bare stanza received, in order.
    pub stanzas: Vec<Element>,
}

#[derive(Default, Clone)]
pub(super) struct Info {
    pub identities: Vec<(&'static str, &'static str)>,
    pub features: Vec<&'static str>,
    pub meta: Vec<(&'static str, String)>,
}

/// A connection to the fake server.
#[derive(Clone, Default)]
pub(super) struct FakeDriver {
    pub server: Arc<Mutex<Server>>,
}

impl FakeDriver {
    pub(super) fn with<R>(&self, f: impl FnOnce(&mut Server) -> R) -> R {
        f(&mut self.server.lock().expect("lock must not be poisoned"))
    }

    /// A server with a MUC service, a Spaces service and the given Spaces.
    pub(super) fn remote(spaces: &[SpaceSpec<'_>]) -> Self {
        let driver = Self::default();
        driver.with(|server| {
            server.items.insert(
                (REMOTE.to_owned(), None),
                vec![
                    (MUC.to_owned(), None, None),
                    (SPACES.to_owned(), None, None),
                    ("push.remote.test".to_owned(), None, None),
                ],
            );
            server.infos.insert(
                (MUC.to_owned(), None),
                Info {
                    identities: vec![("conference", "text")],
                    features: vec![MUC_NS],
                    meta: Vec::new(),
                },
            );
            server.infos.insert(
                (SPACES.to_owned(), None),
                Info {
                    identities: vec![("pubsub", "service")],
                    features: vec![PUBSUB_NS, SPACES_NS],
                    meta: Vec::new(),
                },
            );
            server.infos.insert(
                ("push.remote.test".to_owned(), None),
                Info {
                    identities: vec![("pubsub", "push")],
                    features: vec!["urn:xmpp:push:0"],
                    meta: Vec::new(),
                },
            );
            let mut listed = Vec::new();
            for (node, title, rooms) in spaces {
                listed.push((SPACES.to_owned(), Some((*node).to_owned()), None));
                server.infos.insert(
                    (SPACES.to_owned(), Some((*node).to_owned())),
                    Info {
                        identities: Vec::new(),
                        features: Vec::new(),
                        meta: vec![
                            ("pubsub#type", SPACES_NS.to_owned()),
                            ("pubsub#title", (*title).to_owned()),
                            ("pubsub#description", format!("About {title}")),
                        ],
                    },
                );
                server.spaces.insert(
                    (SPACES.to_owned(), (*node).to_owned()),
                    rooms
                        .iter()
                        .map(|(jid, name)| ((*jid).to_owned(), name.map(str::to_owned)))
                        .collect(),
                );
            }
            server.items.insert((SPACES.to_owned(), None), listed);
        });
        driver
    }

    pub(super) fn set_muc_rooms(&self, rooms: &[(&str, &str)]) {
        self.with(|server| {
            server.items.insert(
                (MUC.to_owned(), None),
                rooms
                    .iter()
                    .map(|(jid, name)| ((*jid).to_owned(), None, Some((*name).to_owned())))
                    .collect(),
            );
        });
    }

    pub(super) fn set_space_rooms(&self, node: &str, rooms: &[(&str, Option<&str>)]) {
        self.with(|server| {
            server.spaces.insert(
                (SPACES.to_owned(), node.to_owned()),
                rooms
                    .iter()
                    .map(|(jid, name)| ((*jid).to_owned(), name.map(str::to_owned)))
                    .collect(),
            );
        });
    }

    pub(super) fn bookmarked(&self, jid: &str) -> Option<(Option<String>, bool)> {
        self.with(|server| {
            server
                .bookmarks
                .get(jid)
                .map(|(name, autojoin, _)| (name.clone(), *autojoin))
        })
    }

    pub(super) fn bookmarks(&self) -> Vec<String> {
        self.with(|server| server.bookmarks.keys().cloned().collect())
    }

    /// The occupant JIDs of join presences sent, in order.
    pub(super) fn joins(&self) -> Vec<String> {
        self.presences(None)
    }

    /// The occupant JIDs of leave presences sent, in order.
    pub(super) fn leaves(&self) -> Vec<String> {
        self.presences(Some("unavailable"))
    }

    fn presences(&self, kind: Option<&str>) -> Vec<String> {
        self.with(|server| {
            server
                .stanzas
                .iter()
                .filter(|stanza| stanza.is("presence", CLIENT_NS) && stanza.attr("type") == kind)
                .filter_map(|stanza| stanza.attr("to").map(str::to_owned))
                .collect()
        })
    }

    pub(super) fn iq_count(&self) -> usize {
        self.with(|server| server.iqs.len())
    }
}

fn result(children: Vec<Element>) -> Element {
    el("iq", CLIENT_NS, &[("type", "result")], children)
}

impl Server {
    fn answer(&mut self, iq: &Element) -> ClientResult<Element> {
        if let Some(query) = iq.get_child("query", DISCO_INFO_NS) {
            if iq.attr("to").is_none() {
                // The account itself: PEP, with publish-options unless a test removes it.
                let mut children = vec![el(
                    "identity",
                    DISCO_INFO_NS,
                    &[("category", "pubsub"), ("type", "pep")],
                    vec![],
                )];
                if !self.account_without_publish_options {
                    children.push(el(
                        "feature",
                        DISCO_INFO_NS,
                        &[("var", "http://jabber.org/protocol/pubsub#publish-options")],
                        vec![],
                    ));
                }
                return Ok(el(
                    "iq",
                    CLIENT_NS,
                    &[("type", "result")],
                    vec![el("query", DISCO_INFO_NS, &[], children)],
                ));
            }
            return self.disco_info(iq, query);
        }
        if let Some(query) = iq.get_child("query", DISCO_ITEMS_NS) {
            return self.disco_items(iq, query);
        }
        let Some(pubsub) = iq.get_child("pubsub", PUBSUB_NS) else {
            return Err(stanza_error("feature-not-implemented"));
        };
        let to = iq.attr("to");
        if let Some(items) = pubsub.get_child("items", PUBSUB_NS) {
            return self.pubsub_items(to, items);
        }
        if let Some(subscribe) = pubsub.get_child("subscribe", PUBSUB_NS) {
            return self.subscribe(to, subscribe);
        }
        if let Some(unsubscribe) = pubsub.get_child("unsubscribe", PUBSUB_NS) {
            return self.unsubscribe(to, unsubscribe);
        }
        if let Some(publish) = pubsub.get_child("publish", PUBSUB_NS) {
            return Ok(self.publish_bookmark(publish));
        }
        if let Some(retract) = pubsub.get_child("retract", PUBSUB_NS) {
            return self.retract_bookmark(retract);
        }
        Err(stanza_error("feature-not-implemented"))
    }

    fn disco_info(&self, iq: &Element, query: &Element) -> ClientResult<Element> {
        let to = iq.attr("to").unwrap_or_default().to_owned();
        let node = query.attr("node").map(str::to_owned);
        let Some(info) = self.infos.get(&(to, node.clone())).cloned() else {
            return Err(stanza_error("service-unavailable"));
        };
        let mut children: Vec<Element> = info
            .identities
            .iter()
            .map(|(category, kind)| {
                el(
                    "identity",
                    DISCO_INFO_NS,
                    &[("category", category), ("type", kind)],
                    Vec::new(),
                )
            })
            .collect();
        children.extend(
            info.features
                .iter()
                .map(|var| el("feature", DISCO_INFO_NS, &[("var", var)], Vec::new())),
        );
        if !info.meta.is_empty() {
            let mut fields = vec![el(
                "field",
                DATA_FORMS_NS,
                &[("var", "FORM_TYPE"), ("type", "hidden")],
                vec![
                    el("value", DATA_FORMS_NS, &[], Vec::new()).tap_text(PUBSUB_METADATA_FORM_TYPE)
                ],
            )];
            fields.extend(info.meta.iter().map(|(var, value)| {
                el(
                    "field",
                    DATA_FORMS_NS,
                    &[("var", var)],
                    vec![el("value", DATA_FORMS_NS, &[], Vec::new()).tap_text(value)],
                )
            }));
            children.push(el("x", DATA_FORMS_NS, &[("type", "result")], fields));
        }
        let mut attrs: Vec<(&str, &str)> = Vec::new();
        if let Some(node) = node.as_deref() {
            attrs.push(("node", node));
        }
        Ok(result(vec![el("query", DISCO_INFO_NS, &attrs, children)]))
    }

    fn disco_items(&self, iq: &Element, query: &Element) -> ClientResult<Element> {
        let to = iq.attr("to").unwrap_or_default().to_owned();
        let node = query.attr("node").map(str::to_owned);
        let Some(entries) = self.items.get(&(to, node)) else {
            return Err(stanza_error("item-not-found"));
        };
        let children = entries
            .iter()
            .map(|(jid, node, name)| {
                let mut attrs = vec![("jid", jid.as_str())];
                if let Some(node) = node {
                    attrs.push(("node", node));
                }
                if let Some(name) = name {
                    attrs.push(("name", name));
                }
                el("item", DISCO_ITEMS_NS, &attrs, Vec::new())
            })
            .collect();
        Ok(result(vec![el("query", DISCO_ITEMS_NS, &[], children)]))
    }

    fn pubsub_items(&self, to: Option<&str>, items: &Element) -> ClientResult<Element> {
        let node = items.attr("node").unwrap_or_default();
        if node == BOOKMARKS_NS && to.is_none() {
            let children = self
                .bookmarks
                .iter()
                .map(|(jid, (name, autojoin, nick))| {
                    let mut attrs: Vec<(&str, &str)> = Vec::new();
                    if *autojoin {
                        attrs.push(("autojoin", "true"));
                    }
                    if let Some(name) = name {
                        attrs.push(("name", name));
                    }
                    let nick_child = nick
                        .iter()
                        .map(|nick| el("nick", BOOKMARKS_NS, &[], Vec::new()).tap_text(nick));
                    el(
                        "item",
                        PUBSUB_NS,
                        &[("id", jid)],
                        vec![el("conference", BOOKMARKS_NS, &attrs, nick_child.collect())],
                    )
                })
                .collect();
            return Ok(result(vec![el(
                "pubsub",
                PUBSUB_NS,
                &[],
                vec![el("items", PUBSUB_NS, &[("node", BOOKMARKS_NS)], children)],
            )]));
        }
        let key = (to.unwrap_or_default().to_owned(), node.to_owned());
        if self.unreadable.contains(&key) {
            return Err(stanza_error("service-unavailable"));
        }
        let Some(rooms) = self.spaces.get(&key) else {
            return Err(stanza_error("item-not-found"));
        };
        let mut children: Vec<Element> = rooms
            .iter()
            .map(|(jid, name)| {
                let attrs: Vec<(&str, &str)> =
                    name.iter().map(|name| ("name", name.as_str())).collect();
                el(
                    "item",
                    PUBSUB_NS,
                    &[("id", jid)],
                    vec![el("conference", BOOKMARKS_NS, &attrs, Vec::new())],
                )
            })
            .collect();
        // A Space also holds images; they are not rooms.
        children.push(el(
            "item",
            PUBSUB_NS,
            &[("id", "urn:xmpp:spaces:avatar:metadata:0")],
            vec![el("metadata", "urn:xmpp:avatar:metadata", &[], Vec::new())],
        ));
        Ok(result(vec![el(
            "pubsub",
            PUBSUB_NS,
            &[],
            vec![el("items", PUBSUB_NS, &[("node", node)], children)],
        )]))
    }

    fn subscribe(&mut self, to: Option<&str>, subscribe: &Element) -> ClientResult<Element> {
        if let Some(condition) = &self.subscribe_error {
            return Err(stanza_error(condition));
        }
        let node = subscribe.attr("node").unwrap_or_default().to_owned();
        let subid = format!("sub-{}", self.subscriptions.len() + 1);
        self.subscriptions.push((
            to.unwrap_or_default().to_owned(),
            node.clone(),
            subid.clone(),
        ));
        Ok(result(vec![el(
            "pubsub",
            PUBSUB_NS,
            &[],
            vec![el(
                "subscription",
                PUBSUB_NS,
                &[
                    ("node", &node),
                    ("jid", subscribe.attr("jid").unwrap_or_default()),
                    ("subid", &subid),
                    ("subscription", "subscribed"),
                ],
                Vec::new(),
            )],
        )]))
    }

    fn unsubscribe(&mut self, to: Option<&str>, unsubscribe: &Element) -> ClientResult<Element> {
        if let Some(condition) = &self.unsubscribe_error {
            return Err(stanza_error(condition));
        }
        let node = unsubscribe.attr("node").unwrap_or_default();
        let service = to.unwrap_or_default();
        self.subscriptions
            .retain(|(held_service, held_node, _)| !(held_service == service && held_node == node));
        Ok(result(Vec::new()))
    }

    fn publish_bookmark(&mut self, publish: &Element) -> Element {
        if let Some(item) = publish.get_child("item", PUBSUB_NS) {
            let id = item.attr("id").unwrap_or_default().to_owned();
            if let Some(conference) = item.get_child("conference", BOOKMARKS_NS) {
                let nick = conference
                    .get_child("nick", BOOKMARKS_NS)
                    .map(Element::text);
                self.bookmarks.insert(
                    id,
                    (
                        conference.attr("name").map(str::to_owned),
                        conference.attr("autojoin") == Some("true"),
                        nick,
                    ),
                );
            }
        }
        result(Vec::new())
    }

    fn retract_bookmark(&mut self, retract: &Element) -> ClientResult<Element> {
        let id = retract
            .get_child("item", PUBSUB_NS)
            .and_then(|item| item.attr("id"))
            .unwrap_or_default();
        if self.bookmarks.remove(id).is_none() {
            return Err(stanza_error("item-not-found"));
        }
        Ok(result(Vec::new()))
    }
}

trait TapText {
    fn tap_text(self, text: &str) -> Self;
}

impl TapText for Element {
    fn tap_text(mut self, text: &str) -> Self {
        self.append_text_node(text);
        self
    }
}

impl CommandDriver for FakeDriver {
    fn send_iq(
        &self,
        iq: Element,
    ) -> impl std::future::Future<Output = ClientResult<Element>> + '_ {
        let answer = self.with(|server| {
            let answer = server.answer(&iq);
            server.iqs.push(iq);
            answer
        });
        async move { answer }
    }
}

impl RemoteSpaceDriver for FakeDriver {
    fn send_stanza(
        &self,
        stanza: Element,
    ) -> impl std::future::Future<Output = ClientResult<()>> + '_ {
        self.with(|server| server.stanzas.push(stanza));
        async { Ok(()) }
    }
}

/// A store that remembers what was saved and how often.
#[derive(Default)]
pub(super) struct CountingStore {
    inner: MemoryFollowedSpaceStore,
    saves: Mutex<usize>,
}

impl CountingStore {
    pub(super) fn saves(&self) -> usize {
        *self.saves.lock().expect("lock must not be poisoned")
    }
}

impl FollowedSpaceStore for CountingStore {
    fn load(&self, account: &BareJid) -> Vec<FollowedSpace> {
        self.inner.load(account)
    }

    fn save(&self, account: &BareJid, spaces: &[FollowedSpace]) {
        *self.saves.lock().expect("lock must not be poisoned") += 1;
        self.inner.save(account, spaces);
    }
}

pub(super) fn client_with(store: Arc<CountingStore>) -> RemoteSpaces {
    RemoteSpaces::new(bare(ACCOUNT), "alice".to_owned(), store)
}

pub(super) fn client() -> RemoteSpaces {
    client_with(Arc::new(CountingStore::default()))
}
