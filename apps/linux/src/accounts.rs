//! Several accounts at once: who an account is, what state it is in, and the
//! rules for keeping some of them connected. No GTK here.
//!
//! The model is the multi-server plan's (sections 2 to 5). An account is one
//! (server origin, bare JID) pair. Its [`AccountKey`] is the stable, opaque
//! id every per-account name is built from: the queue file, the settings
//! file, the notification ids and the action targets. Nothing that belongs to
//! an account may be named by a JID, a room or a message id alone, because two
//! servers can hold the same text.

use std::collections::HashMap;
use std::fmt;

use aws_lc_rs::digest;
use serde::{Deserialize, Serialize};

use crate::auth::store::StoredAccount;
use crate::reconnect;

/// Accounts connected at once; the rest are paused until selected.
pub const LIVE_CAP: usize = 5;

/// Hex digits of the key: 16, the first eight bytes of the digest.
const KEY_LEN: usize = 16;

/// An account's stable id: `hex(sha256(origin + "\n" + bare JID))[0..16]`.
///
/// The origin is the normalized server origin (`ServerUrl`'s display form)
/// and the JID the bare JID from the session answer, so the same person on
/// two servers, and two people on one server, all get different keys.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct AccountKey(String);

impl TryFrom<String> for AccountKey {
    type Error = &'static str;

    fn try_from(raw: String) -> Result<Self, Self::Error> {
        Self::parse(&raw).ok_or("not an account key")
    }
}

impl From<AccountKey> for String {
    fn from(key: AccountKey) -> Self {
        key.0
    }
}

impl AccountKey {
    pub fn derive(origin: &str, bare_jid: &str) -> Self {
        let mut input = Vec::with_capacity(origin.len() + 1 + bare_jid.len());
        input.extend_from_slice(origin.as_bytes());
        input.push(b'\n');
        input.extend_from_slice(bare_jid.as_bytes());
        let hash = digest::digest(&digest::SHA256, &input);
        let hex: String = hash
            .as_ref()
            .iter()
            .take(KEY_LEN / 2)
            .map(|byte| format!("{byte:02x}"))
            .collect();
        Self(hex)
    }

    pub fn of(account: &StoredAccount) -> Self {
        Self::derive(
            &account.server.to_string(),
            account.session.jid.to_string().as_str(),
        )
    }

    /// A key read back from a file name or an action target. Anything that
    /// is not 16 lowercase hex digits is refused, so a key is always safe
    /// in a path.
    pub fn parse(raw: &str) -> Option<Self> {
        (raw.len() == KEY_LEN
            && raw
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)))
        .then(|| Self(raw.to_string()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for AccountKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Why an account has no session right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Standing {
    /// A session runs (or is being retried by its own controller).
    Running,
    /// Not started or stopped on purpose: over the live cap, or the window
    /// is closed and the account is not kept connected.
    Paused,
    /// The server rejected the session. The credential and the data stay;
    /// only signing in again changes it.
    NeedsSignIn,
}

/// What a tile shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Connecting,
    Connected,
    Offline,
    Paused,
    NeedsSignIn,
}

impl Status {
    pub fn of(standing: Standing, link: reconnect::State) -> Self {
        match standing {
            Standing::NeedsSignIn => Self::NeedsSignIn,
            Standing::Paused => Self::Paused,
            Standing::Running => match link {
                reconnect::State::Online => Self::Connected,
                reconnect::State::Connecting { .. } | reconnect::State::Stopped => Self::Connecting,
                reconnect::State::Waiting { .. } | reconnect::State::NoNetwork { .. } => {
                    Self::Offline
                }
            },
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Connecting => "connecting",
            Self::Connected => "connected",
            Self::Offline => "offline",
            Self::Paused => "paused",
            Self::NeedsSignIn => "needs sign-in",
        }
    }

    /// The style class that draws the ring (`data/style.css`): green,
    /// amber, grey and red.
    pub fn css_class(self) -> &'static str {
        match self {
            Self::Connected => "account-connected",
            Self::Connecting => "account-connecting",
            Self::Offline | Self::Paused => "account-offline",
            Self::NeedsSignIn => "account-needs-sign-in",
        }
    }
}

/// What the live-cap and background rules need to know of one account.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Slot {
    pub key: AccountKey,
    /// It holds a session now.
    pub live: bool,
    /// Larger is more recent: when it was last selected.
    pub touched: u64,
    /// "Stay connected" while the window is closed.
    pub keep: bool,
}

/// The accounts to start at launch: the active one first, then the rest in
/// order, up to the cap.
pub fn startup_live(order: &[AccountKey], active: &AccountKey) -> Vec<AccountKey> {
    let mut live = Vec::new();
    if order.contains(active) {
        live.push(active.clone());
    }
    for key in order {
        if live.len() >= LIVE_CAP {
            break;
        }
        if !live.contains(key) {
            live.push(key.clone());
        }
    }
    live
}

/// Selecting a paused account when the cap is reached parks one other live
/// account: the least recently selected, one that is not kept in the
/// background first. `None` when there is room.
pub fn park_for(slots: &[Slot], wanted: &AccountKey) -> Option<AccountKey> {
    let live = slots.iter().filter(|slot| slot.live).count();
    if live < LIVE_CAP {
        return None;
    }
    slots
        .iter()
        .filter(|slot| slot.live && slot.key != *wanted)
        .min_by_key(|slot| (slot.keep, slot.touched))
        .map(|slot| slot.key.clone())
}

/// What the window being closed disconnects: live accounts the user did not
/// ask to keep connected.
pub fn background_parks(slots: &[Slot]) -> Vec<AccountKey> {
    slots
        .iter()
        .filter(|slot| slot.live && !slot.keep)
        .map(|slot| slot.key.clone())
        .collect()
}

/// The neighbour of `from` in the rail, wrapping round.
pub fn step(order: &[AccountKey], from: &AccountKey, forward: bool) -> Option<AccountKey> {
    let at = order.iter().position(|key| key == from)?;
    let next = if forward {
        (at + 1) % order.len()
    } else {
        (at + order.len() - 1) % order.len()
    };
    order.get(next).cloned()
}

/// Unread bookkeeping for one account, by conversation key (a room or DM
/// JID, or a thread of one). The window's own `unread` map is the selected
/// account's view of the same thing; this is what a background account
/// keeps while another is selected.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Unread {
    counts: HashMap<String, u32>,
    mentions: HashMap<String, u32>,
}

impl Unread {
    /// What the server inbox says: replaces everything.
    pub fn snapshot(counts: impl IntoIterator<Item = (String, u32)>) -> Self {
        Self {
            counts: counts.into_iter().filter(|(_, count)| *count > 0).collect(),
            mentions: HashMap::new(),
        }
    }

    pub fn set(&mut self, key: &str, count: u32) {
        if count == 0 {
            self.counts.remove(key);
            self.mentions.remove(key);
        } else {
            self.counts.insert(key.to_string(), count);
        }
    }

    /// A message the user has not seen arrived.
    pub fn arrival(&mut self, key: &str, mentions_me: bool) {
        let count = self.counts.entry(key.to_string()).or_default();
        *count = count.saturating_add(1);
        if mentions_me {
            let count = self.mentions.entry(key.to_string()).or_default();
            *count = count.saturating_add(1);
        }
    }

    /// Whether the conversation had anything unread.
    pub fn read(&mut self, key: &str) -> bool {
        self.mentions.remove(key);
        self.counts.remove(key).is_some_and(|count| count > 0)
    }

    pub fn has(&self, key: &str) -> bool {
        self.counts.get(key).is_some_and(|count| *count > 0)
    }

    pub fn total(&self) -> u32 {
        self.counts
            .values()
            .fold(0u32, |sum, count| sum.saturating_add(*count))
    }

    pub fn mentions(&self) -> u32 {
        self.mentions
            .values()
            .fold(0u32, |sum, count| sum.saturating_add(*count))
    }

    pub fn counts(&self) -> &HashMap<String, u32> {
        &self.counts
    }
}

/// The GNotification id for a conversation of an account, so a newer
/// message replaces the older notification, opening the conversation
/// withdraws it, and the same room on two servers never shares one.
pub fn notification_id(account: &AccountKey, conversation: &str) -> String {
    format!("conversation:{account}:{conversation}")
}

/// A tile's count badge: nothing for zero, "99+" past two digits.
pub fn badge(count: u32) -> Option<String> {
    match count {
        0 => None,
        1..=99 => Some(count.to_string()),
        _ => Some("99+".to_string()),
    }
}

/// What a screen reader and the tooltip say of a tile.
pub fn describe(name: &str, server: &str, status: Status, unread: u32, mentions: u32) -> String {
    let mut text = format!("{name} on {server}, {}", status.label());
    if unread > 0 {
        text.push_str(&format!(", {unread} unread"));
    }
    if mentions > 0 {
        text.push_str(&format!(", {mentions} mentions"));
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(origin: &str, jid: &str) -> AccountKey {
        AccountKey::derive(origin, jid)
    }

    fn slot(name: &str, live: bool, touched: u64, keep: bool) -> Slot {
        Slot {
            key: key("https://one.example", name),
            live,
            touched,
            keep,
        }
    }

    #[test]
    fn a_key_is_sixteen_lowercase_hex_digits() {
        let account = key("https://xmpp.waddle.social", "alice@waddle.social");
        assert_eq!(account.as_str().len(), 16);
        assert_eq!(AccountKey::parse(account.as_str()), Some(account));
    }

    #[test]
    fn the_key_matches_the_shared_definition() {
        // sha256("https://a.example\nalice@a.example") = 7bd6..., first eight bytes.
        let digest = digest::digest(&digest::SHA256, b"https://a.example\nalice@a.example");
        let expected: String = digest.as_ref()[..8]
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        assert_eq!(
            key("https://a.example", "alice@a.example").as_str(),
            expected
        );
    }

    #[test]
    fn the_same_person_on_two_servers_and_two_people_on_one_differ() {
        let a = key("https://one.example", "alice@one.example");
        let b = key("https://two.example", "alice@one.example");
        let c = key("https://one.example", "bob@one.example");
        assert_ne!(a, b);
        assert_ne!(a, c);
        assert_ne!(b, c);
        // The separator keeps "ab" + "c" apart from "a" + "bc".
        assert_ne!(key("https://ab", "c@x"), key("https://a", "bc@x"));
    }

    #[test]
    fn a_key_from_outside_is_refused_unless_it_is_safe_in_a_path() {
        for raw in [
            "",
            "abc",
            "../../etc/passwd",
            "0123456789ABCDEF",
            "0123456789abcdeg",
            "0123456789abcdef0",
            "0123456789abcde/",
        ] {
            assert_eq!(AccountKey::parse(raw), None, "{raw}");
        }
        assert!(AccountKey::parse("0123456789abcdef").is_some());
    }

    #[test]
    fn a_connection_state_becomes_a_tile_status() {
        use reconnect::State;
        let waiting = State::Waiting {
            attempt: 2,
            delay: std::time::Duration::from_secs(4),
        };
        assert_eq!(
            Status::of(Standing::Running, State::Online),
            Status::Connected
        );
        assert_eq!(
            Status::of(Standing::Running, State::Connecting { attempt: 0 }),
            Status::Connecting
        );
        assert_eq!(Status::of(Standing::Running, waiting), Status::Offline);
        assert_eq!(
            Status::of(Standing::Running, State::NoNetwork { attempt: 0 }),
            Status::Offline
        );
        // A standing that is not "running" wins over whatever the
        // controller last said.
        assert_eq!(
            Status::of(Standing::NeedsSignIn, State::Online),
            Status::NeedsSignIn
        );
        assert_eq!(Status::of(Standing::Paused, State::Online), Status::Paused);
    }

    #[test]
    fn startup_starts_the_active_account_first_and_stops_at_the_cap() {
        let order: Vec<AccountKey> = (0..7)
            .map(|n| key("https://s.example", &format!("u{n}@s.example")))
            .collect();
        let live = startup_live(&order, &order[6]);
        assert_eq!(live.len(), LIVE_CAP);
        assert_eq!(live[0], order[6]);
        assert_eq!(live[1..], order[0..4]);
        // Fewer than the cap: all of them, in order.
        let live = startup_live(&order[..2], &order[0]);
        assert_eq!(live, order[..2]);
        // An active key that is not in the list is not invented.
        assert_eq!(startup_live(&order[..2], &order[5]), order[..2]);
    }

    #[test]
    fn at_the_cap_the_least_recent_unkept_account_is_parked() {
        let mut slots = vec![
            slot("a", true, 0, true),
            slot("b", true, 1, false),
            slot("c", true, 3, false),
            slot("d", true, 9, false),
            slot("e", true, 2, false),
            slot("f", false, 0, false),
        ];
        let wanted = slots[5].key.clone();
        // The oldest idle account that is not kept connected goes, even
        // though the kept one was used longer ago.
        assert_eq!(park_for(&slots, &wanted), Some(slots[1].key.clone()));
        // When every account is kept, the oldest one goes.
        for slot in &mut slots[1..5] {
            slot.keep = true;
        }
        assert_eq!(park_for(&slots, &wanted), Some(slots[0].key.clone()));
        // With room, nothing is parked.
        slots[4].live = false;
        assert_eq!(park_for(&slots, &wanted), None);
    }

    #[test]
    fn the_account_being_selected_is_never_its_own_victim() {
        let slots: Vec<Slot> = ["a", "b", "c", "d", "e"]
            .iter()
            .enumerate()
            .map(|(at, name)| slot(name, true, at as u64, false))
            .collect();
        // "a" is the oldest, but it is the one wanted (it is live already).
        assert_eq!(park_for(&slots, &slots[0].key), Some(slots[1].key.clone()));
    }

    #[test]
    fn closing_the_window_parks_only_accounts_not_kept() {
        let slots = vec![
            slot("a", true, 1, true),
            slot("b", true, 2, false),
            slot("c", false, 3, false),
        ];
        assert_eq!(background_parks(&slots), vec![slots[1].key.clone()]);
    }

    #[test]
    fn stepping_wraps_in_both_directions() {
        let order: Vec<AccountKey> = ["a", "b", "c"]
            .iter()
            .map(|name| key("https://s.example", name))
            .collect();
        assert_eq!(step(&order, &order[2], true), Some(order[0].clone()));
        assert_eq!(step(&order, &order[0], false), Some(order[2].clone()));
        assert_eq!(step(&order, &order[0], true), Some(order[1].clone()));
        assert_eq!(step(&order[..1], &order[0], true), Some(order[0].clone()));
        assert_eq!(step(&order, &key("https://x", "y"), true), None);
    }

    #[test]
    fn unread_counts_arrivals_mentions_and_reads() {
        let mut unread = Unread::default();
        unread.arrival("room@c.example", false);
        unread.arrival("room@c.example", true);
        unread.arrival("peer@s.example", false);
        assert_eq!(unread.total(), 3);
        assert_eq!(unread.mentions(), 1);
        assert!(unread.read("room@c.example"));
        assert!(!unread.read("room@c.example"));
        assert_eq!(unread.total(), 1);
        assert_eq!(unread.mentions(), 0);
        unread.set("peer@s.example", 0);
        assert_eq!(unread.total(), 0);
        unread.set("a", 4);
        assert!(unread.has("a"));
        unread.set("a", 0);
        assert!(!unread.has("a"));
    }

    #[test]
    fn a_snapshot_replaces_what_was_counted_and_drops_zeroes() {
        let mut unread = Unread::default();
        unread.arrival("old", true);
        unread = Unread::snapshot([("new".to_string(), 4), ("zero".to_string(), 0)]);
        assert_eq!(unread.total(), 4);
        assert!(!unread.has("old"));
        assert!(!unread.has("zero"));
        assert_eq!(unread.mentions(), 0);
    }

    #[test]
    fn identical_room_jids_on_two_accounts_do_not_share_unread_or_notification_ids() {
        let a = key("https://one.example", "alice@one.example");
        let b = key("https://two.example", "alice@two.example");
        let room = "lobby@rooms.shared.example";

        let mut in_a = Unread::default();
        let in_b = Unread::default();
        in_a.arrival(room, true);
        assert!(in_a.has(room));
        assert!(!in_b.has(room));
        assert_eq!(in_b.total(), 0);

        assert_ne!(notification_id(&a, room), notification_id(&b, room));
        assert_eq!(notification_id(&a, room), notification_id(&a, room));
        // A thread of the room has its own id under the same account.
        assert_ne!(
            notification_id(&a, room),
            notification_id(&a, &format!("{room}\nthread-1"))
        );
        assert!(notification_id(&a, room).contains(a.as_str()));
    }

    #[test]
    fn badges_cap_at_ninety_nine() {
        assert_eq!(badge(0), None);
        assert_eq!(badge(7).as_deref(), Some("7"));
        assert_eq!(badge(99).as_deref(), Some("99"));
        assert_eq!(badge(100).as_deref(), Some("99+"));
    }

    #[test]
    fn a_tile_is_described_for_a_screen_reader() {
        assert_eq!(
            describe("alice", "one.example", Status::Connected, 0, 0),
            "alice on one.example, connected"
        );
        assert_eq!(
            describe("bob", "two.example", Status::NeedsSignIn, 3, 1),
            "bob on two.example, needs sign-in, 3 unread, 1 mentions"
        );
    }
}
