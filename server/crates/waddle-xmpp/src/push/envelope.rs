//! Push notification envelope: typed plaintext for the chat service
//! worker and per-class transport policy (TTL / Urgency / Topic).
//!
//! The envelope is the only thing the service worker sees after AES-GCM
//! decryption. It is JSON-serialized with a `"v": 1` schema discriminator
//! so the SW can switch on it cleanly when PR-D3 lands.
//!
//! Per-class policy is held inside [`PushClass`] (bucket size, TTL,
//! urgency) so the publish-job worker doesn't have to plumb three
//! correlated parameters through every call site — picking the class is
//! enough.

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use serde::Serialize;
use sha2::{Digest, Sha256};

use super::constants::{DEFAULT_PLAINTEXT_BUCKET, DM_PLAINTEXT_BUCKET};
use super::sender::Urgency;
use super::types::{PushTopic, PushTopicParseError};

/// Push notification classes recognized by the chat service worker.
///
/// Per-class TTL / Urgency / bucket-size are encapsulated here so the
/// publish-job worker selects policy by class rather than wiring three
/// correlated parameters per call site.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PushClass {
    /// One-to-one direct message. Larger plaintext bucket (1024 bytes)
    /// covers most DM bodies without splitting; `Urgency::High`; longer
    /// TTL — DMs are user-personal and should survive offline periods.
    DirectMessage,
    /// Missed 1:1 call alert. Uses DM delivery policy with a separate
    /// topic so it cannot replace a pending message notification.
    MissedCall,
    /// Mention in a multi-user room. Small bucket (256 bytes); high
    /// urgency; medium TTL — mentions are time-sensitive and shouldn't
    /// fan out a 1 KiB body for every device.
    Mention,
    /// General room notification (non-mention). Small bucket; normal
    /// urgency; short TTL — coalesce aggressively.
    Room,
    /// The account read a conversation elsewhere: clear its banner. Carries
    /// no message, so it may be dropped and never needs to wake a device.
    Read,
}

impl PushClass {
    /// Plaintext bucket size fed to [`super::encrypt::encrypt`] —
    /// padding target so encrypted body length never leaks plaintext
    /// length.
    pub fn bucket_size(self) -> usize {
        match self {
            PushClass::DirectMessage | PushClass::MissedCall => DM_PLAINTEXT_BUCKET,
            PushClass::Mention | PushClass::Room | PushClass::Read => DEFAULT_PLAINTEXT_BUCKET,
        }
    }

    /// RFC 8030 §5.2 `TTL` header in seconds — how long the relay
    /// should hold the message if the device is offline.
    pub fn ttl(self) -> u32 {
        match self {
            PushClass::DirectMessage | PushClass::MissedCall => 7 * 24 * 60 * 60, // 7 days
            PushClass::Mention => 24 * 60 * 60,                                   // 1 day
            PushClass::Room => 4 * 60 * 60,                                       // 4 hours
            PushClass::Read => 10 * 60,                                           // 10 minutes
        }
    }

    /// RFC 8030 §5.3 `Urgency` header. DMs/mentions wake the device;
    /// general room traffic stays at normal so battery-saver delays it.
    pub fn urgency(self) -> Urgency {
        match self {
            PushClass::DirectMessage | PushClass::MissedCall | PushClass::Mention => Urgency::High,
            PushClass::Room => Urgency::Normal,
            PushClass::Read => Urgency::Low,
        }
    }

    fn discriminant_byte(self) -> u8 {
        match self {
            PushClass::DirectMessage => b'd',
            PushClass::MissedCall => b'c',
            PushClass::Mention => b'm',
            PushClass::Room => b'r',
            PushClass::Read => b'x',
        }
    }
}

/// Granular notification class emitted by the chat client in
/// `<context xmlns='urn:waddle:push:context:0' class='...'/>`. Typed
/// closed enum so the dispatch boundary never carries an unknown
/// class string into the envelope — XML-parse is the one place this
/// is validated; downstream sees a typed value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum NotificationClass {
    /// Incoming XEP-0353 call invitation; delivered only to PushKit nodes.
    Call,
    /// Missed 1:1 call; delivered through ordinary alert nodes.
    MissedCall,
    /// 1:1 direct message.
    Dm,
    /// 1:1 direct message that explicitly @-mentions the recipient.
    DmMention,
    /// Personal @-mention in a MUC.
    PersonalMention,
    /// @-mention scoped to a channel the recipient subscribes to.
    ChannelMention,
    /// @-mention in a channel the recipient currently has open.
    ActiveChannelMention,
    /// `@everyone` / `@here` broadcast.
    NotifyAll,
}

/// Parse error for [`NotificationClass`]. The class string comes from
/// the typed `<context>` element on the wire — an unknown value is a
/// publisher protocol violation, not a runtime hazard.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
#[error("unknown notification class: {0:?}")]
pub struct NotificationClassParseError(pub Box<str>);

impl NotificationClass {
    pub const fn allows_display_names(self) -> bool {
        !matches!(self, Self::Call)
    }

    pub const fn is_room(self) -> bool {
        match self {
            Self::PersonalMention
            | Self::ChannelMention
            | Self::ActiveChannelMention
            | Self::NotifyAll => true,
            Self::Call | Self::MissedCall | Self::Dm | Self::DmMention => false,
        }
    }

    pub fn from_db_value(s: &str) -> Result<Self, NotificationClassParseError> {
        match s {
            "call" => Ok(Self::Call),
            "missed_call" => Ok(Self::MissedCall),
            "dm" => Ok(Self::Dm),
            "dm_mention" => Ok(Self::DmMention),
            "personal_mention" => Ok(Self::PersonalMention),
            "channel_mention" => Ok(Self::ChannelMention),
            "active_channel_mention" => Ok(Self::ActiveChannelMention),
            "notify_all" => Ok(Self::NotifyAll),
            other => Err(NotificationClassParseError(other.into())),
        }
    }

    pub fn as_db_value(self) -> &'static str {
        match self {
            Self::Call => "call",
            Self::MissedCall => "missed_call",
            Self::Dm => "dm",
            Self::DmMention => "dm_mention",
            Self::PersonalMention => "personal_mention",
            Self::ChannelMention => "channel_mention",
            Self::ActiveChannelMention => "active_channel_mention",
            Self::NotifyAll => "notify_all",
        }
    }

    /// Fold the granular class onto the transport-policy
    /// [`PushClass`] (TTL / Urgency / bucket-size). DM-family →
    /// `DirectMessage`; per-user mentions → `Mention`; `@everyone`
    /// broadcast → `Room` (lower urgency, shorter TTL).
    pub fn transport_policy(self) -> PushClass {
        match self {
            // VoIP expiry is carried in the call metadata, never derived from this TTL.
            Self::Call | Self::Dm | Self::DmMention => PushClass::DirectMessage,
            Self::MissedCall => PushClass::MissedCall,
            Self::PersonalMention | Self::ChannelMention | Self::ActiveChannelMention => {
                PushClass::Mention
            }
            Self::NotifyAll => PushClass::Room,
        }
    }
}

/// Compatibility shim for callers that still receive an untyped class
/// string from somewhere they can't (yet) parse strictly. Prefer
/// [`NotificationClass::from_db_value`] + [`NotificationClass::transport_policy`]
/// in new code.
pub fn push_class_for_db_value(class: &str) -> PushClass {
    NotificationClass::from_db_value(class)
        .map(NotificationClass::transport_policy)
        .unwrap_or(PushClass::Mention)
}

/// `"v": 1` envelope serialized into the encrypted body.
///
/// Field names are intentionally short — every byte after padding
/// counts towards the relay's body-size ceiling.
///
/// XEP-0357 §4 forbids the push service from receiving message
/// content, so this envelope carries only routing metadata; the chat
/// service worker uses it to decide *how* to render a generic
/// "new message" notification and to wake the app for the real body.
#[derive(Debug, Clone, Serialize)]
pub struct PushEnvelope<'a> {
    /// Schema version. Always `1` for this PR; PR-D3's SW switches on
    /// it.
    pub v: u8,
    /// Granular notification class (e.g. `"dm"`, `"personal_mention"`,
    /// `"channel_mention"`). Carries finer detail than the transport
    /// [`PushClass`] so the SW can pick the right localized banner.
    pub class: &'a str,
    /// Conversation bare JID (DM peer or MUC room).
    pub conversation: &'a str,
    /// XEP-0201 thread id, if the publishing chat client included one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thread: Option<&'a str>,
    /// Stanza item id of the originating message — lets the SW
    /// deduplicate against an earlier in-band notification.
    #[serde(skip_serializing_if = "item_is_absent")]
    pub item: &'a str,
    /// Server-side unread count snapshot (XEP-0357 `message-count`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unread: Option<u64>,
    /// Position of the message in its conversation archive (the room's
    /// archive, or the recipient's own for a 1:1 chat); a thread reply's
    /// position is its position in the room archive. On a `read` envelope it
    /// is the position the conversation (or thread) is read through: every
    /// banner with `seq` at or below it is read. Absent when unknown.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub seq: Option<u64>,
    /// Bare JID of the account the push was sent to. One device can hold
    /// several signed-in accounts behind a single push subscription, so
    /// the client needs it to open the conversation in the right account.
    pub to: &'a str,
}

impl<'a> PushEnvelope<'a> {
    pub fn new(
        class: &'a str,
        conversation: &'a str,
        thread: Option<&'a str>,
        item: &'a str,
        unread: Option<u64>,
        to: &'a str,
    ) -> Self {
        Self {
            v: 1,
            class,
            conversation,
            thread,
            item,
            unread,
            seq: None,
            to,
        }
    }

    #[must_use]
    pub fn with_seq(mut self, seq: Option<u64>) -> Self {
        self.seq = seq;
        self
    }

    /// Serialize to the byte string that gets fed to
    /// [`super::encrypt::encrypt`]. JSON is canonical-ish (serde's
    /// struct order is the declaration order) but the SW does not
    /// require canonicalization.
    pub fn to_plaintext(&self) -> Vec<u8> {
        serde_json::to_vec(self).expect("envelope serializes as JSON")
    }
}

/// Build an RFC 8030 §5.4 `Topic` for `(class, recipient, conversation)`.
///
/// The relay uses `Topic` to coalesce queued messages: a newer push
/// with the same topic replaces an older one. One browser subscription
/// can serve several signed-in accounts, so the recipient is part of the
/// topic: two accounts in the same room never replace each other's push.
/// We hash the inputs to avoid leaking bare JIDs to the relay (and to fit
/// the §5.4 32-char ceiling regardless of JID length).
///
/// Output: 32 base64url-no-pad characters over the first 24 bytes of
/// `SHA-256(class-discriminant || 0x00 || recipient || 0x00 || conversation)`.
/// No JID contains NUL, so the separators are unambiguous. 192 bits is
/// plenty of collision resistance for dedup-keying.
pub fn push_topic_for(class: PushClass, recipient: &str, conversation: &str) -> PushTopic {
    let mut hasher = Sha256::new();
    hasher.update([class.discriminant_byte()]);
    hasher.update([0u8]); // unambiguous separator so `(d, "abc")` ≠ `(da, "bc")`
    hasher.update(recipient.as_bytes());
    hasher.update([0u8]);
    hasher.update(conversation.as_bytes());
    let digest = hasher.finalize();
    let encoded = URL_SAFE_NO_PAD.encode(&digest[..24]);
    debug_assert_eq!(encoded.len(), 32);
    PushTopic::try_new(encoded).unwrap_or_else(|err: PushTopicParseError| {
        // Cannot happen: base64url alphabet is a strict subset of the
        // RFC 8030 §5.4 topic-char alphabet, and 24 bytes → exactly 32
        // chars stays at the 32-char ceiling. Surface as an assert so a
        // future input change is caught loudly rather than silently
        // truncated.
        panic!("push_topic_for produced invalid PushTopic: {err:?}");
    })
}

/// A read-clear envelope names no message.
fn item_is_absent(item: &&str) -> bool {
    item.is_empty()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_clear_envelope_has_no_item_and_low_urgency() {
        let envelope = PushEnvelope::new(
            "read",
            "room@muc.example.com",
            Some("t1"),
            "",
            Some(3),
            "alice@example.com",
        )
        .with_seq(Some(41));
        let json: serde_json::Value =
            serde_json::from_slice(&envelope.to_plaintext()).expect("json");
        assert_eq!(
            json,
            serde_json::json!({
                "v": 1,
                "class": "read",
                "conversation": "room@muc.example.com",
                "thread": "t1",
                "unread": 3,
                "seq": 41,
                "to": "alice@example.com",
            })
        );
        assert_eq!(PushClass::Read.urgency(), Urgency::Low);
        assert!(PushClass::Read.ttl() < PushClass::Room.ttl());
    }

    #[test]
    fn call_class_round_trips_and_has_high_urgency() {
        let class = NotificationClass::from_db_value("call").expect("call class");
        assert_eq!(class, NotificationClass::Call);
        assert_eq!(class.as_db_value(), "call");
        assert_eq!(class.transport_policy().urgency(), Urgency::High);
    }

    #[test]
    fn missed_call_keeps_dm_policy_with_a_separate_topic() {
        let class = NotificationClass::from_db_value("missed_call").expect("missed call class");
        assert_eq!(class, NotificationClass::MissedCall);
        assert_eq!(class.as_db_value(), "missed_call");
        let policy = class.transport_policy();
        assert_eq!(policy.bucket_size(), PushClass::DirectMessage.bucket_size());
        assert_eq!(policy.ttl(), PushClass::DirectMessage.ttl());
        assert_eq!(policy.urgency(), PushClass::DirectMessage.urgency());
        let topic = push_topic_for(policy, "bob@example.com", "alice@example.com");
        for message in [NotificationClass::Dm, NotificationClass::DmMention] {
            assert_ne!(
                topic,
                push_topic_for(
                    message.transport_policy(),
                    "bob@example.com",
                    "alice@example.com"
                )
            );
        }
        let envelope = PushEnvelope::new(
            class.as_db_value(),
            "alice@example.com",
            None,
            "retract-1",
            Some(7),
            "bob@example.com",
        );
        let value: serde_json::Value =
            serde_json::from_slice(&envelope.to_plaintext()).expect("JSON");
        assert_eq!(value["class"], "missed_call");
        assert_eq!(value["unread"], 7);
    }

    #[test]
    fn class_bucket_size_picks_dm_vs_default() {
        assert_eq!(PushClass::DirectMessage.bucket_size(), DM_PLAINTEXT_BUCKET);
        assert_eq!(PushClass::Mention.bucket_size(), DEFAULT_PLAINTEXT_BUCKET);
        assert_eq!(PushClass::Room.bucket_size(), DEFAULT_PLAINTEXT_BUCKET);
    }

    #[test]
    fn class_ttl_is_per_class() {
        assert!(PushClass::DirectMessage.ttl() > PushClass::Mention.ttl());
        assert!(PushClass::Mention.ttl() > PushClass::Room.ttl());
    }

    #[test]
    fn class_urgency_is_per_class() {
        assert_eq!(PushClass::DirectMessage.urgency(), Urgency::High);
        assert_eq!(PushClass::Mention.urgency(), Urgency::High);
        assert_eq!(PushClass::Room.urgency(), Urgency::Normal);
    }

    #[test]
    fn envelope_serializes_v1_schema() {
        let env = PushEnvelope::new(
            "dm",
            "alice@example.com",
            Some("thread-abc"),
            "item-123",
            Some(3),
            "bob@example.com",
        );
        let bytes = env.to_plaintext();
        let s = std::str::from_utf8(&bytes).unwrap();
        let json: serde_json::Value = serde_json::from_str(s).unwrap();
        assert_eq!(json["v"], 1);
        assert_eq!(json["class"], "dm");
        assert_eq!(json["conversation"], "alice@example.com");
        assert_eq!(json["thread"], "thread-abc");
        assert_eq!(json["item"], "item-123");
        assert_eq!(json["unread"], 3);
        assert_eq!(json["to"], "bob@example.com");
    }

    #[test]
    fn envelope_omits_optional_fields_when_absent() {
        let env = PushEnvelope::new(
            "dm",
            "alice@example.com",
            None,
            "item-x",
            None,
            "bob@example.com",
        );
        let json: serde_json::Value = serde_json::from_slice(&env.to_plaintext()).unwrap();
        assert!(json.get("unread").is_none(), "unread must be omitted");
        assert!(json.get("thread").is_none(), "thread must be omitted");
    }

    #[test]
    fn push_class_for_db_value_maps_granular_classes() {
        assert_eq!(push_class_for_db_value("dm"), PushClass::DirectMessage);
        assert_eq!(
            push_class_for_db_value("dm_mention"),
            PushClass::DirectMessage
        );
        assert_eq!(
            push_class_for_db_value("personal_mention"),
            PushClass::Mention
        );
        assert_eq!(
            push_class_for_db_value("channel_mention"),
            PushClass::Mention
        );
        assert_eq!(
            push_class_for_db_value("active_channel_mention"),
            PushClass::Mention
        );
        // `notify_all` is @everyone broadcast — routes to Room policy
        // (lower urgency, shorter TTL).
        assert_eq!(push_class_for_db_value("notify_all"), PushClass::Room);
        // Unknown falls through to Mention (safer-side default).
        assert_eq!(push_class_for_db_value("anything-else"), PushClass::Mention);
    }

    #[test]
    fn topic_is_32_chars_and_alphabet_valid() {
        let topic = push_topic_for(
            PushClass::Mention,
            "bob@example.com",
            "room@conf.example.com",
        );
        assert_eq!(topic.as_str().len(), 32);
        // Constructor enforces RFC 8030 §5.4 alphabet — the round-trip
        // proves it.
        let again = PushTopic::try_new(topic.as_str().to_string()).expect("alphabet-valid");
        assert_eq!(again.as_str(), topic.as_str());
    }

    #[test]
    fn topic_differs_by_class() {
        let dm = push_topic_for(
            PushClass::DirectMessage,
            "bob@example.com",
            "alice@example.com",
        );
        let mention = push_topic_for(PushClass::Mention, "bob@example.com", "alice@example.com");
        let room = push_topic_for(PushClass::Room, "bob@example.com", "alice@example.com");
        assert_ne!(dm.as_str(), mention.as_str());
        assert_ne!(mention.as_str(), room.as_str());
        assert_ne!(dm.as_str(), room.as_str());
    }

    #[test]
    fn topic_differs_by_recipient() {
        let alice = push_topic_for(PushClass::Mention, "alice@a.example", "room@muc.a.example");
        let bob = push_topic_for(PushClass::Mention, "bob@b.example", "room@muc.a.example");
        assert_ne!(alice.as_str(), bob.as_str());
    }

    #[test]
    fn topic_is_stable_for_same_inputs() {
        let a = push_topic_for(
            PushClass::DirectMessage,
            "bob@example.com",
            "alice@example.com",
        );
        let b = push_topic_for(
            PushClass::DirectMessage,
            "bob@example.com",
            "alice@example.com",
        );
        assert_eq!(a.as_str(), b.as_str());
    }

    #[test]
    fn topic_separator_prevents_class_concat_collision() {
        // Without the 0x00 separator, `(class='d', conv='abc')` and
        // `(class='da', conv='bc')` would hash to the same bytes. The
        // explicit separator + single-byte discriminant prevents that.
        // We can't synthesize a PushClass::DaBC, but we can prove the
        // hash includes the separator by replicating the construction.
        let mut h = sha2::Sha256::new();
        h.update([b'd', 0u8]);
        h.update(b"bob@example.com");
        h.update([0u8]);
        h.update(b"abc");
        let expected = URL_SAFE_NO_PAD.encode(&h.finalize()[..24]);
        let topic = push_topic_for(PushClass::DirectMessage, "bob@example.com", "abc");
        assert_eq!(topic.as_str(), expected);
    }
}
