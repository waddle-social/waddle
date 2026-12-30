//! Other servers' channels and Spaces: what the browse and manage dialogs
//! show, and how the sidebar groups rooms. No GTK, no network.
//!
//! The protocol verbs are the shared core's
//! (`waddle_xmpp_client::remote_spaces`, through the FFI records in
//! `session_remote.rs`). This module works on plain values so the rules can
//! be tested without a display or a server:
//!
//! * [`parse_domain`] checks what the user typed;
//! * [`ListingView`] is a server's listing with each room's state (can be
//!   added, already added, hosted elsewhere) and the empty and unreadable
//!   cases;
//! * [`Section`] and [`sort_by_section`] put the sidebar's rooms under their
//!   server, then their Space (the web's `channel-grouping.ts`);
//! * [`managed_servers`] is the tree the Manage Servers dialog removes from;
//! * [`room_change`] turns a Space's live notification into a sidebar
//!   change;
//! * the summaries and failure texts the dialogs print.

use std::collections::{BTreeMap, HashSet};

/// A Space on a Spaces service: where it lives and its PubSub node.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SpaceKey {
    pub service: String,
    pub node: String,
}

/// A Space this account follows, as the sidebar and the Manage dialog see
/// it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Followed {
    pub key: SpaceKey,
    pub name: Option<String>,
    /// Bare JIDs of the rooms the Space listed when last applied.
    pub rooms: Vec<String>,
}

impl Followed {
    pub fn title(&self) -> String {
        title_or(self.name.as_deref(), &self.key.node)
    }
}

fn title_or(name: Option<&str>, fallback: &str) -> String {
    name.map(str::trim)
        .filter(|name| !name.is_empty())
        .unwrap_or(fallback)
        .to_string()
}

// ── Addresses ───────────────────────────────────────────────────────────

/// Service labels that name a component of a server, not the server.
const SERVICE_LABELS: [&str; 6] = ["muc", "conference", "conf", "rooms", "spaces", "pubsub"];

/// The server a service host belongs to: `muc.example.org` and
/// `spaces.example.org` are both `example.org`. Only the conventional
/// service labels are removed, so `chat.example.org` stays itself.
pub fn server_domain_for_host(host: &str) -> String {
    let host = host.trim().trim_end_matches('.').to_lowercase();
    let mut labels = host.split('.');
    match (labels.next(), host.matches('.').count()) {
        (Some(first), dots) if dots >= 2 && SERVICE_LABELS.contains(&first) => {
            labels.collect::<Vec<_>>().join(".")
        }
        _ => host,
    }
}

/// The domain of a bare JID.
pub fn jid_domain(jid: &str) -> &str {
    jid.rsplit_once('@').map_or(jid, |(_, domain)| domain)
}

fn bare(jid: &str) -> String {
    jid.split('/').next().unwrap_or(jid).to_lowercase()
}

/// Why a typed address was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DomainError {
    Empty,
    NotADomain,
}

impl DomainError {
    pub fn message(self) -> &'static str {
        match self {
            Self::Empty => "Enter a server address, such as waddle.social.",
            Self::NotADomain => "That is not a server address. Use a domain such as waddle.social.",
        }
    }
}

/// A server address as typed: a domain, perhaps pasted as a URL or with an
/// `@` or `xmpp:` prefix. Returns the lowercase domain.
pub fn parse_domain(raw: &str) -> Result<String, DomainError> {
    let mut text = raw.trim();
    if text.is_empty() {
        return Err(DomainError::Empty);
    }
    for prefix in ["https://", "http://", "xmpp:", "wss://", "ws://"] {
        if let Some(rest) = text.strip_prefix(prefix) {
            text = rest;
        }
    }
    let text = text.trim_start_matches('@').trim_start_matches('/');
    let host = text.split(['/', '?', '#']).next().unwrap_or(text);
    let host = host.trim_end_matches('.').to_lowercase();
    let label_ok = |label: &str| {
        !label.is_empty()
            && label.len() <= 63
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
    };
    if host.is_empty() {
        return Err(DomainError::Empty);
    }
    if host.len() > 253 || !host.split('.').all(label_ok) {
        return Err(DomainError::NotADomain);
    }
    Ok(host)
}

// ── Browsing ────────────────────────────────────────────────────────────

/// A room a listing names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListedRoom {
    pub jid: String,
    pub name: Option<String>,
    /// The browsed server itself hosts the room.
    pub joinable: bool,
}

/// A Space a listing names. `rooms` is `None` when they could not be read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListedSpace {
    pub key: SpaceKey,
    pub title: Option<String>,
    pub description: Option<String>,
    pub rooms: Option<Vec<ListedRoom>>,
}

/// What a browse returned.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Listing {
    pub domain: String,
    pub spaces: Vec<ListedSpace>,
    pub loose_rooms: Vec<ListedRoom>,
}

/// The account's own server's Spaces, from browsing its domain, in the
/// shape the sidebar groups by. A Space whose rooms could not be read
/// lists none.
pub fn spaces_of_listing(listing: &Listing) -> Vec<Followed> {
    listing
        .spaces
        .iter()
        .map(|space| Followed {
            key: space.key.clone(),
            name: space.title.clone(),
            rooms: space
                .rooms
                .iter()
                .flatten()
                .map(|room| bare(&room.jid))
                .collect(),
        })
        .collect()
}

/// What the account already has, so the listing can say so.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Known {
    /// Bare JIDs, lowercase, of rooms in the sidebar.
    pub rooms: HashSet<String>,
    pub spaces: HashSet<SpaceKey>,
}

impl Known {
    pub fn new<'a>(rooms: impl IntoIterator<Item = &'a str>, followed: &[Followed]) -> Self {
        Self {
            rooms: rooms.into_iter().map(bare).collect(),
            spaces: followed.iter().map(|space| space.key.clone()).collect(),
        }
    }
}

/// Whether a room can be added from the listing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RoomState {
    /// Add a channel joins it.
    Joinable,
    /// Already in the sidebar.
    Added,
    /// Another server hosts it: shown, never joined in bulk. Its host
    /// decides who may join, so there is no add button.
    OtherServer,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoomView {
    pub jid: String,
    pub title: String,
    pub state: RoomState,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpaceView {
    pub key: SpaceKey,
    pub title: String,
    pub description: Option<String>,
    /// Followed already.
    pub added: bool,
    /// `None`: the Space's rooms could not be read.
    pub rooms: Option<Vec<RoomView>>,
}

impl SpaceView {
    /// Whether Add Space joins at least one room, so the button can say
    /// what it will do.
    pub fn joins_rooms(&self) -> usize {
        self.rooms.as_ref().map_or(0, |rooms| {
            rooms
                .iter()
                .filter(|room| room.state == RoomState::Joinable)
                .count()
        })
    }
}

/// A server's listing, ready to draw.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListingView {
    pub domain: String,
    pub spaces: Vec<SpaceView>,
    /// Public rooms that no listed Space holds.
    pub loose_rooms: Vec<RoomView>,
}

fn room_view(room: &ListedRoom, known: &Known) -> RoomView {
    let title = room
        .name
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map_or_else(
            || {
                room.jid
                    .split_once('@')
                    .map_or(room.jid.as_str(), |(node, _)| node)
                    .to_string()
            },
            str::to_string,
        );
    let state = if known.rooms.contains(&bare(&room.jid)) {
        RoomState::Added
    } else if room.joinable {
        RoomState::Joinable
    } else {
        RoomState::OtherServer
    };
    RoomView {
        jid: room.jid.clone(),
        title,
        state,
    }
}

impl ListingView {
    pub fn new(listing: &Listing, known: &Known) -> Self {
        Self {
            domain: listing.domain.clone(),
            spaces: listing
                .spaces
                .iter()
                .map(|space| SpaceView {
                    key: space.key.clone(),
                    title: title_or(space.title.as_deref(), &space.key.node),
                    description: space
                        .description
                        .as_deref()
                        .map(str::trim)
                        .filter(|text| !text.is_empty())
                        .map(str::to_string),
                    added: known.spaces.contains(&space.key),
                    rooms: space
                        .rooms
                        .as_ref()
                        .map(|rooms| rooms.iter().map(|room| room_view(room, known)).collect()),
                })
                .collect(),
            loose_rooms: listing
                .loose_rooms
                .iter()
                .map(|room| room_view(room, known))
                .collect(),
        }
    }

    /// The server lists no Space and no room: say so instead of showing
    /// buttons that add nothing.
    pub fn is_empty(&self) -> bool {
        self.spaces.is_empty() && self.loose_rooms.is_empty()
    }

    /// Add Everything has something to add: a Space not followed yet, or a
    /// room that can be joined.
    pub fn can_add_everything(&self) -> bool {
        let joinable = |rooms: &[RoomView]| rooms.iter().any(|r| r.state == RoomState::Joinable);
        self.spaces
            .iter()
            .any(|space| !space.added || space.rooms.as_deref().is_some_and(joinable))
            || joinable(&self.loose_rooms)
    }

    /// The sidebar entries (address, name) for rooms that were joined, named
    /// as the listing names them.
    pub fn conversations_for(&self, joined: &[String]) -> Vec<(String, String)> {
        let rooms = self
            .spaces
            .iter()
            .flat_map(|space| space.rooms.iter().flatten())
            .chain(&self.loose_rooms);
        let mut named: Vec<(String, String)> = Vec::new();
        for room in rooms {
            if joined.iter().any(|jid| bare(jid) == bare(&room.jid))
                && named.iter().all(|(jid, _)| bare(jid) != bare(&room.jid))
            {
                named.push((room.jid.clone(), room.title.clone()));
            }
        }
        // A joined room the listing does not name keeps its address's node.
        for jid in joined {
            if named.iter().all(|(known, _)| bare(known) != bare(jid)) {
                named.push((jid.clone(), jid_node(jid).to_string()));
            }
        }
        named
    }

    /// Spaces whose rooms were not readable.
    pub fn unreadable_spaces(&self) -> usize {
        self.spaces
            .iter()
            .filter(|space| space.rooms.is_none())
            .count()
    }
}

// ── Failures and results ────────────────────────────────────────────────

/// Why a request failed, in terms the dialogs explain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Failure {
    NotConnected,
    /// The address was refused before anything was sent.
    BadAddress,
    /// The server did not answer, or the connection broke.
    Unreachable,
    /// The server answered with a stanza error condition.
    Refused(String),
    Other,
}

/// A title and a sentence for a failure. `subject` is what was being
/// asked for: "server", "room" or "Space".
pub fn failure_text(failure: &Failure, subject: &str) -> (String, String) {
    match failure {
        Failure::NotConnected => (
            "Not connected".to_string(),
            "Connect to your server first, then try again.".to_string(),
        ),
        Failure::BadAddress => (
            format!("That {subject} can't be found"),
            "Check the address and try again.".to_string(),
        ),
        Failure::Unreachable => (
            unreachable_title(subject),
            "It did not answer in time or could not be found. Check the address, or try again later."
                .to_string(),
        ),
        Failure::Refused(condition) => match condition.as_str() {
            "registration-required" => (
                format!("You don't have access to this {subject}"),
                "Only members can join. Ask one of its admins to add you.".to_string(),
            ),
            "forbidden" | "not-authorized" | "not-allowed" => (
                format!("You don't have access to this {subject}"),
                "Its server refused the request. Retrying will not help until an admin there allows it."
                    .to_string(),
            ),
            "item-not-found" | "service-unavailable" | "remote-server-not-found" => (
                format!("This {subject} isn't available"),
                "Its server doesn't offer it. It may have been removed, or it is not open to accounts on other servers."
                    .to_string(),
            ),
            "remote-server-timeout" => (
                unreachable_title(subject),
                "Its server did not answer in time. This is usually temporary.".to_string(),
            ),
            other => (
                format!("The {subject} can't be used right now"),
                format!("Its server answered {other}."),
            ),
        },
        Failure::Other => (
            format!("The {subject} can't be used right now"),
            "Something went wrong. Try again.".to_string(),
        ),
    }
}

fn unreachable_title(subject: &str) -> String {
    if subject == "server" {
        "The server can't be reached".to_string()
    } else {
        format!("The {subject}'s server can't be reached")
    }
}

fn plural(count: usize, one: &str, many: &str) -> String {
    format!("{count} {}", if count == 1 { one } else { many })
}

/// What adding did, for the toast and the dialog.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AddReport {
    pub followed: usize,
    /// Addresses of the rooms joined, saved or not.
    pub joined: Vec<String>,
    /// Of `joined`, how many had no bookmark saved: the server will not keep
    /// private data private (XEP-0223 §6), so other devices will not list them.
    pub not_saved: usize,
    pub failed: usize,
    pub other_server: usize,
}

impl AddReport {
    pub fn summary(&self) -> String {
        let mut parts = Vec::new();
        if self.followed > 0 {
            parts.push(format!(
                "Following {}",
                plural(self.followed, "Space", "Spaces")
            ));
        }
        parts.push(format!(
            "{} joined",
            plural(self.joined.len(), "room", "rooms")
        ));
        if self.not_saved > 0 {
            parts.push(format!(
                "{} not saved for your other devices, because your server can't keep them private",
                self.not_saved
            ));
        }
        if self.failed > 0 {
            parts.push(format!("{} could not be joined", self.failed));
        }
        if self.other_server > 0 {
            parts.push(format!(
                "{} left alone (hosted on another server)",
                self.other_server
            ));
        }
        format!(
            "Added. {}. Each room's own server decides who may join.",
            parts.join(", ")
        )
    }
}

/// What removing did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RemoveReport {
    pub unfollowed: usize,
    pub unsubscribe_failed: usize,
    pub removed: usize,
    pub failed: usize,
}

impl RemoveReport {
    pub fn summary(&self) -> String {
        let mut text = format!("Removed. {} left", plural(self.removed, "room", "rooms"));
        if self.unfollowed > 0 {
            text.push_str(&format!(
                ", {} unfollowed",
                plural(self.unfollowed, "Space", "Spaces")
            ));
        }
        text.push('.');
        if self.failed > 0 {
            text.push_str(&format!(
                " {} could not be removed from your bookmarks.",
                plural(self.failed, "room", "rooms")
            ));
        }
        if self.unsubscribe_failed > 0 {
            text.push_str(&format!(
                " {} could not be told you left; it is no longer followed here.",
                plural(self.unsubscribe_failed, "server", "servers")
            ));
        }
        text
    }
}

// ── Sidebar grouping ────────────────────────────────────────────────────

/// What kind of sidebar entry a conversation is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tier {
    Room,
    GroupChat,
    Direct,
}

/// Where a conversation sits in the sidebar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Section {
    /// This server's rooms no Space lists, and its group chats.
    Rooms,
    /// This server's rooms under the Space that lists them (the account's
    /// own server: the Server → Space → Channel hierarchy).
    Home {
        server: String,
        space: SpaceKey,
        label: String,
    },
    /// Rooms hosted on another server: under the server, then the Space
    /// that lists them. `space` is `None` for rooms no followed Space
    /// lists.
    Remote {
        server: String,
        space: Option<SpaceKey>,
        /// The Space's title; unused for the loose group, which has no heading.
        label: String,
    },
    Direct,
}

/// The label of rooms no followed Space lists.
pub const LOOSE_LABEL: &str = "Channels";

/// The Space (if any) that lists `room`: the first followed Space that
/// names it.
fn space_of<'a>(room: &str, followed: &'a [Followed]) -> Option<&'a Followed> {
    let room = bare(room);
    followed
        .iter()
        .find(|space| space.rooms.iter().any(|listed| bare(listed) == room))
}

/// Whether `jid` is hosted on a server other than `home`.
pub fn is_remote(jid: &str, home: &str) -> bool {
    server_domain_for_host(jid_domain(jid)) != server_domain_for_host(home)
}

/// The section of a conversation. `home` is the account's own domain;
/// `home_spaces` its own server's Spaces with their rooms, `followed` the
/// Spaces followed on other servers.
pub fn section_of(
    tier: Tier,
    jid: &str,
    home: &str,
    home_spaces: &[Followed],
    followed: &[Followed],
) -> Section {
    match tier {
        Tier::Direct => Section::Direct,
        Tier::GroupChat => Section::Rooms,
        Tier::Room if !is_remote(jid, home) => match space_of(jid, home_spaces) {
            Some(space) => Section::Home {
                server: server_domain_for_host(home),
                space: space.key.clone(),
                label: space.title(),
            },
            None => Section::Rooms,
        },
        Tier::Room => {
            let server = server_domain_for_host(jid_domain(jid));
            match space_of(jid, followed) {
                Some(space) => Section::Remote {
                    server,
                    space: Some(space.key.clone()),
                    label: space.title(),
                },
                None => Section::Remote {
                    server,
                    space: None,
                    label: LOOSE_LABEL.to_string(),
                },
            }
        }
    }
}

type OrderKey = (u8, String, u8, String);

fn order_key(section: &Section) -> OrderKey {
    match section {
        // The own server's Spaces (by title), then the rooms in none.
        Section::Home { label, .. } => (0, String::new(), 0, label.to_lowercase()),
        Section::Rooms => (0, String::new(), 1, String::new()),
        Section::Remote {
            server,
            space,
            label,
        } => (
            1,
            server.clone(),
            // A server's loose channels after its Spaces, as on the web.
            u8::from(space.is_none()),
            label.to_lowercase(),
        ),
        Section::Direct => (2, String::new(), 0, String::new()),
    }
}

/// Order `items` by section: this server's rooms, then each other server
/// (by name) with its Spaces (by title) and loose channels last, then DMs.
/// The sort is stable, so a room's thread rows (same address) stay under it
/// and the order inside a section is the caller's.
pub fn sort_by_section<T>(items: &mut [T], section: impl Fn(&T) -> Section) {
    items.sort_by_cached_key(|item| order_key(&section(item)));
}

/// The tile a server or Space shows until it has an image of its own: its
/// first letter, and one of four tints (0 to 3) chosen by the name so
/// neighbours tell apart. The same rule as the web, Apple and Android.
pub fn generated_tile(name: &str) -> (String, u8) {
    let name = name.trim();
    let hash = name.to_lowercase().chars().fold(0u32, |hash, c| {
        hash.wrapping_mul(31).wrapping_add(c as u32) & 0x7fff_ffff
    });
    let initial = name
        .chars()
        .next()
        .map_or_else(|| "?".to_string(), |c| c.to_uppercase().collect());
    (initial, (hash % 4) as u8)
}

/// The server a one-at-a-time sidebar shows: the stored choice while it is
/// still listed, else the account's own, else the first listed.
pub fn shown_server(stored: Option<&str>, domains: &[String], home: &str) -> String {
    stored
        .and_then(|stored| domains.iter().find(|domain| domain.as_str() == stored))
        .or_else(|| domains.iter().find(|domain| domain.as_str() == home))
        .or_else(|| domains.first())
        .cloned()
        .unwrap_or_else(|| home.to_string())
}

/// Whether the row in `section` shows when only `shown` is listed. Direct
/// messages belong to no server and always show.
pub fn visible_on(section: &Section, shown: &str, home: &str) -> bool {
    match section {
        Section::Direct => true,
        Section::Rooms | Section::Home { .. } => {
            server_domain_for_host(home) == server_domain_for_host(shown)
        }
        Section::Remote { server, .. } => server_domain_for_host(shown) == *server,
    }
}

/// The servers a one-at-a-time sidebar offers: the account's own first,
/// then each other server with a followed Space or a room, by name.
pub fn listed_servers(
    home: &str,
    followed: &[Followed],
    room_jids: impl IntoIterator<Item = String>,
) -> Vec<String> {
    let own = server_domain_for_host(home);
    let mut others: Vec<String> = followed
        .iter()
        .map(|space| server_domain_for_host(&space.key.service))
        .chain(
            room_jids
                .into_iter()
                .map(|jid| server_domain_for_host(jid_domain(&jid))),
        )
        .filter(|domain| *domain != own)
        .collect();
    others.sort();
    others.dedup();
    std::iter::once(own).chain(others).collect()
}

/// The heading above a sidebar row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Header {
    /// A top-level heading: "Rooms", "Direct Messages", or a server.
    pub heading: Option<String>,
    /// The Space under a server heading; none for rooms no Space lists.
    pub subheading: Option<String>,
    /// The heading names a server rather than a kind of room.
    pub server: bool,
    /// The server's domain, in a quiet line under a name it gave itself.
    pub detail: Option<String>,
    /// The avatar URL of the Space under the heading, only for a Space on
    /// the account's own server (ADR-0020 D4).
    pub avatar: Option<String>,
    /// The banner URL of that Space, under the same rule.
    pub banner: Option<String>,
}

impl Header {
    /// A server heading shows the name the server gives itself, with its
    /// domain beneath; one that names none keeps the domain alone.
    pub fn named(mut self, name_of: impl Fn(&str) -> Option<String>) -> Self {
        if self.server {
            if let Some(domain) = self.heading.take() {
                match name_of(&domain) {
                    Some(name) if name != domain => {
                        self.heading = Some(name);
                        self.detail = Some(domain);
                    }
                    _ => self.heading = Some(domain),
                }
            }
        }
        self
    }
}

/// The image the Space `section` names published: a home Space's by its
/// name in `home`, a followed Space's by its key in `remote`.
pub fn image_for(
    section: &Section,
    home: &std::collections::HashMap<String, String>,
    remote: &std::collections::HashMap<SpaceKey, String>,
) -> Option<String> {
    match section {
        Section::Home { label, .. } => home.get(label).cloned(),
        Section::Remote {
            space: Some(space), ..
        } => remote.get(space).cloned(),
        _ => None,
    }
}

/// What to draw above a row in `section` that follows one in `previous`
/// (`None` for the first row). `None`: no header.
pub fn header_for(section: &Section, previous: Option<&Section>) -> Option<Header> {
    if previous == Some(section) {
        return None;
    }
    match section {
        Section::Rooms => Some(Header {
            heading: Some("Rooms".to_string()),
            subheading: None,
            server: false,
            detail: None,
            avatar: None,
            banner: None,
        }),
        Section::Direct => Some(Header {
            heading: Some("Direct Messages".to_string()),
            subheading: None,
            server: false,
            detail: None,
            avatar: None,
            banner: None,
        }),
        Section::Home { server, label, .. } => {
            let new_server = !matches!(
                previous,
                Some(Section::Home { server: before, .. }) if before == server
            );
            Some(Header {
                heading: new_server.then(|| server.clone()),
                subheading: Some(label.clone()),
                server: new_server,
                detail: None,
                avatar: None,
                banner: None,
            })
        }
        Section::Remote {
            server,
            space,
            label,
        } => {
            let new_server = !matches!(
                previous,
                Some(Section::Remote { server: before, .. }) if before == server
            );
            // Rooms no Space lists sit under the server with no heading of
            // their own: Spaces are the only categories.
            let subheading = space.as_ref().map(|_| label.clone());
            if !new_server && subheading.is_none() {
                return None;
            }
            Some(Header {
                heading: new_server.then(|| server.clone()),
                subheading,
                server: new_server,
                detail: None,
                avatar: None,
                banner: None,
            })
        }
    }
}

// ── Manage ──────────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManagedRoom {
    pub jid: String,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManagedSpace {
    pub key: SpaceKey,
    pub title: String,
    pub rooms: Vec<ManagedRoom>,
}

/// One other server the account has added something from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManagedServer {
    pub domain: String,
    /// Followed Spaces of this server, with the rooms of them in the
    /// sidebar.
    pub spaces: Vec<ManagedSpace>,
    /// Rooms in the sidebar that no followed Space lists.
    pub channels: Vec<ManagedRoom>,
}

/// The servers the account has added from: every followed Space, and every
/// room in the sidebar hosted elsewhere. `rooms` are (address, name) of
/// the sidebar's rooms.
pub fn managed_servers(
    rooms: &[(String, String)],
    home: &str,
    followed: &[Followed],
) -> Vec<ManagedServer> {
    let mut servers: BTreeMap<String, ManagedServer> = BTreeMap::new();
    let entry = |servers: &mut BTreeMap<String, ManagedServer>, domain: &str| {
        servers
            .entry(domain.to_string())
            .or_insert_with(|| ManagedServer {
                domain: domain.to_string(),
                spaces: Vec::new(),
                channels: Vec::new(),
            });
    };
    for space in followed {
        let domain = server_domain_for_host(&space.key.service);
        // A Space of this account's own server is not "another server".
        if domain == server_domain_for_host(home) {
            continue;
        }
        entry(&mut servers, &domain);
        if let Some(server) = servers.get_mut(&domain) {
            server.spaces.push(ManagedSpace {
                key: space.key.clone(),
                title: space.title(),
                rooms: Vec::new(),
            });
        }
    }
    let mut seen = HashSet::new();
    for (jid, name) in rooms {
        if !is_remote(jid, home) || !seen.insert(bare(jid)) {
            continue;
        }
        let domain = server_domain_for_host(jid_domain(jid));
        entry(&mut servers, &domain);
        let room = ManagedRoom {
            jid: jid.clone(),
            name: name.clone(),
        };
        let Some(server) = servers.get_mut(&domain) else {
            continue;
        };
        let holder = space_of(jid, followed).map(|space| space.key.clone());
        match holder.and_then(|key| server.spaces.iter_mut().find(|space| space.key == key)) {
            Some(space) => space.rooms.push(room),
            None => server.channels.push(room),
        }
    }
    let mut servers: Vec<ManagedServer> = servers.into_values().collect();
    for server in &mut servers {
        server
            .spaces
            .sort_by_cached_key(|space| space.title.to_lowercase());
    }
    servers
}

// ── Live changes ────────────────────────────────────────────────────────

/// A room change a followed Space reported.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SpaceEvent {
    Added {
        room: String,
        name: Option<String>,
        /// This client joined it.
        joined: bool,
    },
    Removed {
        room: String,
    },
    Renamed {
        room: String,
        name: Option<String>,
    },
}

/// What the sidebar does about a [`SpaceEvent`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RoomChange {
    Add { room: String, name: String },
    Remove { room: String },
    Rename { room: String, name: String },
}

/// The sidebar change for `event`, given whether a room is in the sidebar.
/// A room the Space lists but this client did not join is not shown; a
/// removal or rename of a room that is not shown does nothing.
pub fn room_change(event: &SpaceEvent, in_sidebar: impl Fn(&str) -> bool) -> Option<RoomChange> {
    match event {
        SpaceEvent::Added {
            room,
            name,
            joined: true,
        } if !in_sidebar(room) => Some(RoomChange::Add {
            room: room.clone(),
            name: title_or(name.as_deref(), jid_node(room)),
        }),
        SpaceEvent::Removed { room } if in_sidebar(room) => {
            Some(RoomChange::Remove { room: room.clone() })
        }
        SpaceEvent::Renamed {
            room,
            name: Some(name),
        } if in_sidebar(room) && !name.trim().is_empty() => Some(RoomChange::Rename {
            room: room.clone(),
            name: name.trim().to_string(),
        }),
        _ => None,
    }
}

fn jid_node(jid: &str) -> &str {
    jid.split_once('@').map_or(jid, |(node, _)| node)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(service: &str, node: &str) -> SpaceKey {
        SpaceKey {
            service: service.to_string(),
            node: node.to_string(),
        }
    }

    fn followed(service: &str, node: &str, name: Option<&str>, rooms: &[&str]) -> Followed {
        Followed {
            key: key(service, node),
            name: name.map(str::to_string),
            rooms: rooms.iter().map(|room| room.to_string()).collect(),
        }
    }

    fn room(jid: &str, name: Option<&str>, joinable: bool) -> ListedRoom {
        ListedRoom {
            jid: jid.to_string(),
            name: name.map(str::to_string),
            joinable,
        }
    }

    #[test]
    fn service_labels_reduce_to_their_server() {
        assert_eq!(server_domain_for_host("muc.waddle.social"), "waddle.social");
        assert_eq!(
            server_domain_for_host("Spaces.Waddle.Social."),
            "waddle.social"
        );
        assert_eq!(
            server_domain_for_host("chat.waddle.social"),
            "chat.waddle.social"
        );
        // Two labels only: `muc.chat` is itself a server name.
        assert_eq!(server_domain_for_host("muc.chat"), "muc.chat");
        assert_eq!(server_domain_for_host("rawkode.chat"), "rawkode.chat");
    }

    #[test]
    fn typed_addresses_become_domains() {
        assert_eq!(parse_domain("waddle.social"), Ok("waddle.social".into()));
        assert_eq!(
            parse_domain("  https://Waddle.Social/chat?x=1 "),
            Ok("waddle.social".into())
        );
        assert_eq!(parse_domain("@waddle.social"), Ok("waddle.social".into()));
        assert_eq!(
            parse_domain("xmpp:waddle.social"),
            Ok("waddle.social".into())
        );
        assert_eq!(parse_domain("waddle.social."), Ok("waddle.social".into()));
        assert_eq!(parse_domain(""), Err(DomainError::Empty));
        assert_eq!(parse_domain("   "), Err(DomainError::Empty));
        assert_eq!(parse_domain("https://"), Err(DomainError::Empty));
        for bad in [
            "wad dle.social",
            "a..b",
            "-a.com",
            "user@host.com",
            "a_b.com",
        ] {
            assert_eq!(parse_domain(bad), Err(DomainError::NotADomain), "{bad}");
        }
    }

    fn listing() -> Listing {
        Listing {
            domain: "waddle.social".into(),
            spaces: vec![
                ListedSpace {
                    key: key("spaces.waddle.social", "general"),
                    title: Some("General".into()),
                    description: Some("  The main place ".into()),
                    rooms: Some(vec![
                        room("chat@muc.waddle.social", Some("chat"), true),
                        room("news@muc.waddle.social", None, true),
                        room("lobby@muc.elsewhere.example", Some("Lobby"), false),
                    ]),
                },
                ListedSpace {
                    key: key("spaces.waddle.social", "private"),
                    title: None,
                    description: None,
                    rooms: None,
                },
            ],
            loose_rooms: vec![room("misc@muc.waddle.social", Some(" "), true)],
        }
    }

    #[test]
    fn a_listing_marks_what_can_be_added() {
        let known = Known::new(["Chat@muc.waddle.social/nick"], &[]);
        let view = ListingView::new(&listing(), &known);
        let general = &view.spaces[0];
        assert_eq!(general.title, "General");
        assert_eq!(general.description.as_deref(), Some("The main place"));
        assert!(!general.added);
        let rooms = general.rooms.as_ref().expect("rooms");
        assert_eq!(rooms[0].state, RoomState::Added);
        assert_eq!(rooms[1].state, RoomState::Joinable);
        assert_eq!(rooms[1].title, "news", "falls back to the address's node");
        assert_eq!(rooms[2].state, RoomState::OtherServer);
        assert_eq!(general.joins_rooms(), 1);
        // A Space with no readable rooms keeps its node as the title.
        let private = &view.spaces[1];
        assert_eq!(private.title, "private");
        assert!(private.rooms.is_none());
        assert_eq!(view.unreadable_spaces(), 1);
        assert_eq!(view.loose_rooms[0].title, "misc");
        assert!(view.can_add_everything());
        assert!(!view.is_empty());
    }

    #[test]
    fn a_followed_space_is_marked_and_a_finished_server_has_nothing_to_add() {
        let done = Listing {
            domain: "waddle.social".into(),
            spaces: vec![ListedSpace {
                key: key("spaces.waddle.social", "general"),
                title: None,
                description: None,
                rooms: Some(vec![room("chat@muc.waddle.social", None, true)]),
            }],
            loose_rooms: vec![],
        };
        let follow = followed("spaces.waddle.social", "general", None, &[]);
        let known = Known::new(["chat@muc.waddle.social"], std::slice::from_ref(&follow));
        let view = ListingView::new(&done, &known);
        assert!(view.spaces[0].added);
        assert!(!view.can_add_everything());
        // Followed, but a room is still not joined: there is something to add.
        let view = ListingView::new(&done, &Known::new([], &[follow]));
        assert!(view.can_add_everything());
    }

    #[test]
    fn joined_rooms_are_named_by_the_listing() {
        let view = ListingView::new(&listing(), &Known::default());
        let joined = vec![
            "NEWS@muc.waddle.social".to_string(),
            "chat@muc.waddle.social".to_string(),
            "misc@muc.waddle.social".to_string(),
            "chat@muc.waddle.social".to_string(),
            "ghost@muc.waddle.social".to_string(),
        ];
        let named = view.conversations_for(&joined);
        let pairs: Vec<(&str, &str)> = named
            .iter()
            .map(|(jid, name)| (jid.as_str(), name.as_str()))
            .collect();
        // In the listing's order and spelling, once each; a room the
        // listing does not name keeps its own address.
        assert_eq!(
            pairs,
            [
                ("chat@muc.waddle.social", "chat"),
                ("news@muc.waddle.social", "news"),
                ("misc@muc.waddle.social", "misc"),
                ("ghost@muc.waddle.social", "ghost"),
            ]
        );
    }

    #[test]
    fn an_empty_listing_is_empty() {
        let empty = Listing {
            domain: "quiet.example".into(),
            spaces: vec![],
            loose_rooms: vec![],
        };
        let view = ListingView::new(&empty, &Known::default());
        assert!(view.is_empty());
        assert!(!view.can_add_everything());
    }

    #[test]
    fn failures_say_what_to_do() {
        let (title, detail) = failure_text(&Failure::Unreachable, "server");
        assert_eq!(title, "The server can't be reached");
        assert_eq!(
            failure_text(&Failure::Unreachable, "room").0,
            "The room's server can't be reached"
        );
        assert!(detail.contains("try again later"));
        let (title, _) = failure_text(&Failure::Refused("forbidden".into()), "room");
        assert_eq!(title, "You don't have access to this room");
        let (title, detail) = failure_text(&Failure::Refused("item-not-found".into()), "Space");
        assert_eq!(title, "This Space isn't available");
        assert!(detail.contains("other servers"));
        let (_, detail) = failure_text(&Failure::Refused("weird".into()), "room");
        assert!(detail.contains("weird"));
        let (title, _) = failure_text(&Failure::NotConnected, "server");
        assert_eq!(title, "Not connected");
    }

    #[test]
    fn summaries_count_each_outcome() {
        let report = AddReport {
            followed: 2,
            joined: (0..5).map(|n| format!("r{n}@muc.x.example")).collect(),
            not_saved: 0,
            failed: 1,
            other_server: 3,
        };
        assert_eq!(
            report.summary(),
            "Added. Following 2 Spaces, 5 rooms joined, 1 could not be joined, 3 left alone (hosted on another server). Each room's own server decides who may join."
        );
        let unsaved = AddReport {
            joined: vec!["a@muc.x.example".into(), "b@muc.x.example".into()],
            not_saved: 1,
            ..Default::default()
        };
        assert_eq!(
            unsaved.summary(),
            "Added. 2 rooms joined, 1 not saved for your other devices, because your server can't keep them private. Each room's own server decides who may join."
        );
        let one = AddReport {
            followed: 0,
            joined: vec!["r@muc.x.example".into()],
            ..Default::default()
        };
        assert_eq!(
            one.summary(),
            "Added. 1 room joined. Each room's own server decides who may join."
        );
        let removed = RemoveReport {
            unfollowed: 1,
            unsubscribe_failed: 1,
            removed: 2,
            failed: 1,
        };
        assert_eq!(
            removed.summary(),
            "Removed. 2 rooms left, 1 Space unfollowed. 1 room could not be removed from your bookmarks. 1 server could not be told you left; it is no longer followed here."
        );
    }

    #[test]
    fn rooms_group_by_server_then_space() {
        let follows = [followed(
            "spaces.waddle.social",
            "general",
            Some("General"),
            &["chat@muc.waddle.social"],
        )];
        let home = "rawkode.chat";
        let at = |tier, jid| section_of(tier, jid, home, &[], &follows);
        assert_eq!(at(Tier::Room, "dev@muc.rawkode.chat"), Section::Rooms);
        assert_eq!(at(Tier::GroupChat, "g@muc.rawkode.chat"), Section::Rooms);
        assert_eq!(at(Tier::Direct, "bob@rawkode.chat"), Section::Direct);
        assert_eq!(
            at(Tier::Room, "CHAT@muc.waddle.social"),
            Section::Remote {
                server: "waddle.social".into(),
                space: Some(key("spaces.waddle.social", "general")),
                label: "General".into(),
            }
        );
        assert_eq!(
            at(Tier::Room, "misc@muc.waddle.social"),
            Section::Remote {
                server: "waddle.social".into(),
                space: None,
                label: "Channels".into(),
            }
        );
    }

    #[test]
    fn a_browse_of_the_own_domain_becomes_its_spaces() {
        let listing = Listing {
            domain: "rawkode.chat".into(),
            spaces: vec![
                ListedSpace {
                    key: key("spaces.rawkode.chat", "studio"),
                    title: Some("Studio".into()),
                    description: None,
                    rooms: Some(vec![room("General@muc.rawkode.chat", None, true)]),
                },
                ListedSpace {
                    key: key("spaces.rawkode.chat", "dark"),
                    title: None,
                    description: None,
                    rooms: None,
                },
            ],
            loose_rooms: vec![],
        };
        let spaces = spaces_of_listing(&listing);
        assert_eq!(spaces[0].title(), "Studio");
        assert_eq!(spaces[0].rooms, ["general@muc.rawkode.chat"]);
        assert_eq!(spaces[1].title(), "dark");
        assert!(spaces[1].rooms.is_empty());
    }

    #[test]
    fn the_own_servers_rooms_group_under_its_spaces() {
        let home_spaces = [
            followed(
                "spaces.rawkode.chat",
                "studio",
                Some("Studio"),
                &["general@muc.rawkode.chat"],
            ),
            followed(
                "spaces.rawkode.chat",
                "ops",
                Some("Ops"),
                &["alerts@muc.rawkode.chat"],
            ),
        ];
        let follows = [followed(
            "spaces.waddle.social",
            "general",
            Some("General"),
            &["chat@muc.waddle.social"],
        )];
        let home = "rawkode.chat";
        let at = |tier, jid| section_of(tier, jid, home, &home_spaces, &follows);
        let studio = Section::Home {
            server: "rawkode.chat".into(),
            space: key("spaces.rawkode.chat", "studio"),
            label: "Studio".into(),
        };
        assert_eq!(at(Tier::Room, "GENERAL@muc.rawkode.chat"), studio);
        // A room no Space lists, and a group chat, stay under "Rooms".
        assert_eq!(at(Tier::Room, "misc@muc.rawkode.chat"), Section::Rooms);
        assert_eq!(at(Tier::GroupChat, "g@muc.rawkode.chat"), Section::Rooms);

        let mut items: Vec<(Tier, &str)> = vec![
            (Tier::Direct, "bob@rawkode.chat"),
            (Tier::Room, "chat@muc.waddle.social"),
            (Tier::Room, "misc@muc.rawkode.chat"),
            (Tier::Room, "general@muc.rawkode.chat"),
            (Tier::Room, "alerts@muc.rawkode.chat"),
        ];
        sort_by_section(&mut items, |(tier, jid)| at(*tier, jid));
        let order: Vec<&str> = items.iter().map(|(_, jid)| *jid).collect();
        assert_eq!(
            order,
            [
                "alerts@muc.rawkode.chat",
                "general@muc.rawkode.chat",
                "misc@muc.rawkode.chat",
                "chat@muc.waddle.social",
                "bob@rawkode.chat",
            ]
        );

        let ops = at(Tier::Room, "alerts@muc.rawkode.chat");
        let heading = |header: Option<Header>| header.map(|h| (h.heading, h.subheading, h.server));
        // The own server's heading starts its first Space only.
        assert_eq!(
            heading(header_for(&ops, None)),
            Some((Some("rawkode.chat".into()), Some("Ops".into()), true))
        );
        assert_eq!(
            heading(header_for(&studio, Some(&ops))),
            Some((None, Some("Studio".into()), false))
        );
        assert_eq!(
            heading(header_for(&Section::Rooms, Some(&studio))),
            Some((Some("Rooms".into()), None, false))
        );
    }

    #[test]
    fn the_sidebar_orders_servers_spaces_then_loose_channels() {
        let follows = [
            followed("spaces.b.example", "zed", Some("Zed"), &["z@muc.b.example"]),
            followed(
                "spaces.b.example",
                "alpha",
                Some("alpha"),
                &["a@muc.b.example"],
            ),
        ];
        let home = "home.example";
        let mut items: Vec<(Tier, &str)> = vec![
            (Tier::Direct, "bob@home.example"),
            (Tier::Room, "loose@muc.b.example"),
            (Tier::Room, "z@muc.b.example"),
            (Tier::Room, "x@muc.a.example"),
            (Tier::Room, "a@muc.b.example"),
            (Tier::Room, "mine@muc.home.example"),
            (Tier::GroupChat, "grp@muc.home.example"),
            // A thread row of z: same address, after its room.
            (Tier::Room, "z@muc.b.example"),
        ];
        sort_by_section(&mut items, |(tier, jid)| {
            section_of(*tier, jid, home, &[], &follows)
        });
        let order: Vec<&str> = items.iter().map(|(_, jid)| *jid).collect();
        assert_eq!(
            order,
            [
                "mine@muc.home.example",
                "grp@muc.home.example",
                "x@muc.a.example",
                "a@muc.b.example",
                "z@muc.b.example",
                "z@muc.b.example",
                "loose@muc.b.example",
                "bob@home.example",
            ]
        );
    }

    #[test]
    fn headers_start_each_server_and_each_space() {
        let space = |server: &str, label: &str| Section::Remote {
            server: server.into(),
            space: Some(key("spaces.x", label)),
            label: label.into(),
        };
        let a1 = space("a.example", "One");
        let a2 = space("a.example", "Two");
        let b1 = space("b.example", "One");
        let heading = |header: Option<Header>| header.map(|h| (h.heading, h.subheading, h.server));
        assert_eq!(
            heading(header_for(&Section::Rooms, None)),
            Some((Some("Rooms".into()), None, false))
        );
        assert_eq!(header_for(&Section::Rooms, Some(&Section::Rooms)), None);
        assert_eq!(
            heading(header_for(&a1, Some(&Section::Rooms))),
            Some((Some("a.example".into()), Some("One".into()), true))
        );
        assert_eq!(header_for(&a1, Some(&a1)), None);
        // Another Space on the same server: only the Space heading.
        assert_eq!(
            heading(header_for(&a2, Some(&a1))),
            Some((None, Some("Two".into()), false))
        );
        assert_eq!(
            heading(header_for(&b1, Some(&a2))),
            Some((Some("b.example".into()), Some("One".into()), true))
        );
        assert_eq!(
            heading(header_for(&Section::Direct, Some(&b1))),
            Some((Some("Direct Messages".into()), None, false))
        );
    }

    #[test]
    fn a_space_shows_the_image_its_server_published() {
        let home_images = std::collections::HashMap::from([(
            "Studio".to_string(),
            "https://x/a.png".to_string(),
        )]);
        let remote_images = std::collections::HashMap::from([(
            key("spaces.a.example", "studio"),
            "https://a.example/b.png".to_string(),
        )]);
        let home = Section::Home {
            server: "waddle.social".into(),
            space: key("spaces.waddle.social", "studio"),
            label: "Studio".into(),
        };
        let remote = Section::Remote {
            server: "a.example".into(),
            space: Some(key("spaces.a.example", "studio")),
            label: "Studio".into(),
        };
        let loose = Section::Remote {
            server: "a.example".into(),
            space: None,
            label: LOOSE_LABEL.into(),
        };
        assert_eq!(
            image_for(&home, &home_images, &remote_images).as_deref(),
            Some("https://x/a.png")
        );
        assert_eq!(
            image_for(&remote, &home_images, &remote_images).as_deref(),
            Some("https://a.example/b.png")
        );
        assert_eq!(image_for(&loose, &home_images, &remote_images), None);
        assert_eq!(
            image_for(&Section::Rooms, &home_images, &remote_images),
            None
        );
    }

    #[test]
    fn a_generated_tile_is_the_first_letter_on_a_stable_tint() {
        assert_eq!(generated_tile("  studio").0, "S");
        assert_eq!(generated_tile("éclair").0, "É");
        assert_eq!(generated_tile("   ").0, "?");
        assert_eq!(generated_tile("Studio").1, generated_tile(" STUDIO ").1);
        let tints: HashSet<u8> = ["Studio", "Planning", "Ops", "General", "Lounge"]
            .iter()
            .map(|name| generated_tile(name).1)
            .collect();
        assert!(tints.len() > 1);
        assert!(tints.iter().all(|tint| *tint < 4));
    }

    #[test]
    fn one_at_a_time_shows_the_chosen_server_and_every_direct_message() {
        let servers = listed_servers(
            "rawkode.chat",
            &[followed(
                "spaces.b.example",
                "x",
                None,
                &["r@muc.b.example"],
            )],
            [
                "loose@muc.a.example".to_string(),
                "mine@muc.rawkode.chat".to_string(),
            ],
        );
        assert_eq!(servers, ["rawkode.chat", "a.example", "b.example"]);

        let home = "rawkode.chat";
        assert_eq!(shown_server(Some("b.example"), &servers, home), "b.example");
        assert_eq!(
            shown_server(Some("gone.example"), &servers, home),
            "rawkode.chat"
        );
        assert_eq!(shown_server(None, &servers[1..], home), "a.example");

        let remote = Section::Remote {
            server: "b.example".into(),
            space: None,
            label: "Channels".into(),
        };
        assert!(visible_on(&remote, "b.example", home));
        assert!(!visible_on(&remote, "rawkode.chat", home));
        assert!(visible_on(&Section::Rooms, "rawkode.chat", home));
        assert!(!visible_on(&Section::Rooms, "b.example", home));
        assert!(visible_on(&Section::Direct, "b.example", home));
    }

    #[test]
    fn rooms_in_no_space_get_no_made_up_heading() {
        let loose = Section::Remote {
            server: "b.example".into(),
            space: None,
            label: LOOSE_LABEL.into(),
        };
        let first = header_for(&loose, None).expect("server heading");
        assert_eq!(first.heading.as_deref(), Some("b.example"));
        assert_eq!(first.subheading, None);
        let other = Section::Remote {
            server: "b.example".into(),
            space: None,
            label: LOOSE_LABEL.into(),
        };
        assert_eq!(header_for(&loose, Some(&other)), None);
    }

    #[test]
    fn a_server_heading_shows_the_name_the_server_gives_itself() {
        let heading = Header {
            heading: Some("rawkode.chat".into()),
            subheading: Some("Studio".into()),
            server: true,
            detail: None,
            avatar: None,
            banner: None,
        };
        let names = |domain: &str| (domain == "rawkode.chat").then(|| "Rawkode Chat".to_string());
        let named = heading.clone().named(names);
        assert_eq!(named.heading.as_deref(), Some("Rawkode Chat"));
        assert_eq!(named.detail.as_deref(), Some("rawkode.chat"));
        let plain = heading.named(|_| None);
        assert_eq!(plain.heading.as_deref(), Some("rawkode.chat"));
        assert_eq!(plain.detail, None);
        // A kind-of-room heading is never renamed.
        let rooms = Header {
            heading: Some("Rooms".into()),
            subheading: None,
            server: false,
            detail: None,
            avatar: None,
            banner: None,
        };
        assert_eq!(rooms.clone().named(|_| Some("X".into())), rooms);
    }

    #[test]
    fn managing_lists_servers_with_their_spaces_and_channels() {
        let follows = [
            followed(
                "spaces.waddle.social",
                "general",
                Some("General"),
                &["chat@muc.waddle.social"],
            ),
            // Followed without joining any room.
            followed("spaces.quiet.example", "lounge", None, &[]),
            // This account's own server's Space is not another server.
            followed("spaces.home.example", "general", None, &[]),
        ];
        let rooms = vec![
            ("mine@muc.home.example".to_string(), "mine".to_string()),
            ("chat@muc.waddle.social".to_string(), "chat".to_string()),
            (
                "chat@muc.waddle.social".to_string(),
                "chat (thread)".to_string(),
            ),
            ("misc@muc.waddle.social".to_string(), "misc".to_string()),
            ("hi@muc.solo.example".to_string(), "hi".to_string()),
        ];
        let servers = managed_servers(&rooms, "home.example", &follows);
        let domains: Vec<&str> = servers.iter().map(|s| s.domain.as_str()).collect();
        assert_eq!(domains, ["quiet.example", "solo.example", "waddle.social"]);
        let waddle = &servers[2];
        assert_eq!(waddle.spaces.len(), 1);
        assert_eq!(waddle.spaces[0].title, "General");
        assert_eq!(waddle.spaces[0].rooms.len(), 1);
        assert_eq!(waddle.channels.len(), 1);
        assert_eq!(waddle.channels[0].jid, "misc@muc.waddle.social");
        let quiet = &servers[0];
        assert_eq!(quiet.spaces[0].title, "lounge");
        assert!(quiet.spaces[0].rooms.is_empty());
        assert_eq!(servers[1].channels.len(), 1);
    }

    #[test]
    fn nothing_added_means_nothing_to_manage() {
        let rooms = vec![("mine@muc.home.example".to_string(), "mine".to_string())];
        assert!(managed_servers(&rooms, "home.example", &[]).is_empty());
    }

    #[test]
    fn space_events_change_the_sidebar() {
        let shown = |jid: &str| jid == "chat@muc.waddle.social";
        let added = |joined| SpaceEvent::Added {
            room: "new@muc.waddle.social".into(),
            name: Some(" New ".into()),
            joined,
        };
        assert_eq!(
            room_change(&added(true), shown),
            Some(RoomChange::Add {
                room: "new@muc.waddle.social".into(),
                name: "New".into()
            })
        );
        // Listed but not joined by this client: not in the sidebar.
        assert_eq!(room_change(&added(false), shown), None);
        // Already shown.
        assert_eq!(
            room_change(
                &SpaceEvent::Added {
                    room: "chat@muc.waddle.social".into(),
                    name: None,
                    joined: true
                },
                shown
            ),
            None
        );
        assert_eq!(
            room_change(
                &SpaceEvent::Added {
                    room: "bare@muc.waddle.social".into(),
                    name: None,
                    joined: true
                },
                shown
            ),
            Some(RoomChange::Add {
                room: "bare@muc.waddle.social".into(),
                name: "bare".into()
            })
        );
        assert_eq!(
            room_change(
                &SpaceEvent::Removed {
                    room: "chat@muc.waddle.social".into()
                },
                shown
            ),
            Some(RoomChange::Remove {
                room: "chat@muc.waddle.social".into()
            })
        );
        assert_eq!(
            room_change(
                &SpaceEvent::Removed {
                    room: "gone@muc.waddle.social".into()
                },
                shown
            ),
            None
        );
        assert_eq!(
            room_change(
                &SpaceEvent::Renamed {
                    room: "chat@muc.waddle.social".into(),
                    name: Some("Chat!".into())
                },
                shown
            ),
            Some(RoomChange::Rename {
                room: "chat@muc.waddle.social".into(),
                name: "Chat!".into()
            })
        );
        assert_eq!(
            room_change(
                &SpaceEvent::Renamed {
                    room: "chat@muc.waddle.social".into(),
                    name: None
                },
                shown
            ),
            None
        );
    }
}
