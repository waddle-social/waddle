//! Per-XEP FFI test suites for the profile publishing exports:
//! user avatar (XEP-0084), vCard4 (XEP-0292), mood (XEP-0107),
//! activity (XEP-0108), and tune (XEP-0118).
//!
//! Pins the pure FFI mapping layer (record ↔ typed-core projections,
//! rating clamp, element-name gate), the exact wire shapes the
//! exported methods emit (through the shared core builders and the
//! recording avatar send seam), and the typed failure behavior
//! (invalid JID / argument, not connected) through an offline client,
//! mirroring `room_admin_tests.rs`.

use std::cell::RefCell;
use std::sync::Arc;

use minidom::Element;

use waddle_xmpp_client::avatar::{
    compute_avatar_item_id, AVATAR_REMOVE_ITEM_ID, NS_AVATAR_DATA, NS_AVATAR_METADATA, NS_PUBSUB,
};
use waddle_xmpp_client::messaging::NS_CLIENT;
use waddle_xmpp_client::pep::{
    build_publish_activity_iq, build_publish_mood_iq, build_publish_tune_iq,
    build_retract_activity_iq, build_retract_mood_iq, build_retract_tune_iq, UserActivity,
    UserMood, GENERAL_ACTIVITIES, NS_ACTIVITY, NS_MOOD, NS_TUNE,
};
use waddle_xmpp_client::xep::xep0292::{parse_vcard4_element, NS_VCARD4, PEP_NODE_VCARD4};

use waddle_xmpp_client::error::{StanzaError, StanzaErrorType, STANZA_CONDITION_ITEM_NOT_FOUND};
use waddle_xmpp_client::ClientError;

use crate::profile_verbs::{
    activity_from_core, mint_request_id, mood_from_core, own_activity_from_lookup,
    own_vcard4_from_lookup, publish_avatar_iqs, require_activity_general,
    require_activity_specific, require_mood_kind, require_pep_element_name, tune_from_core,
    tune_is_empty, tune_to_core, vcard4_from_core, vcard4_to_core, WaddleTune, WaddleVCard4,
    MOOD_KINDS,
};
use crate::{WaddleClient, WaddleClientEvent, WaddleConfig, WaddleError, WaddleEventListener};

struct NullListener;

impl WaddleEventListener for NullListener {
    fn on_event(&self, _event: WaddleClientEvent) {}
}

fn offline_client() -> Arc<WaddleClient> {
    Arc::new(WaddleClient {
        config: WaddleConfig {
            server_url: "wss://xmpp.waddle.test".to_string(),
            jid: "alice@waddle.test".to_string(),
            access_token: "token".to_string(),
            resource: "test".to_string(),
            resumable: true,
        },
        listener: Arc::new(Box::new(NullListener) as Box<dyn WaddleEventListener>),
        handle: tokio::sync::Mutex::new(None),
        inbox_query_gate: tokio::sync::Mutex::new(()),
        display_names: waddle_xmpp_client::DisplayNameDirectory::new(),
        services: tokio::sync::Mutex::default(),
        remote_spaces: Default::default(),
    })
}

/// Walk a PEP publish IQ down to its `<item>`, asserting the envelope
/// targets `node`.
fn publish_item<'a>(iq: &'a Element, node: &str) -> &'a Element {
    assert_eq!(iq.name(), "iq");
    assert_eq!(iq.attr("type"), Some("set"));
    let publish = iq
        .get_child("pubsub", NS_PUBSUB)
        .and_then(|pubsub| pubsub.get_child("publish", NS_PUBSUB))
        .expect("publish");
    assert_eq!(publish.attr("node"), Some(node));
    publish.get_child("item", NS_PUBSUB).expect("item")
}

fn iq_result() -> Element {
    Element::builder("iq", "jabber:client")
        .attr(minidom::rxml::xml_ncname!("type").to_owned(), "result")
        .attr(minidom::rxml::xml_ncname!("id").to_owned(), "r")
        .build()
}

fn full_tune() -> WaddleTune {
    WaddleTune {
        artist: Some("The Beatles".to_string()),
        title: Some("Come Together".to_string()),
        source: Some("Abbey Road".to_string()),
        track: Some("1".to_string()),
        uri: Some("https://music.example.com/abbey-road/1".to_string()),
        length_seconds: Some(259),
        rating: Some(9),
    }
}

// ── XEP-0084 user avatar ─────────────────────────────────────────────

mod xep0084 {
    use super::*;

    /// Drive [`publish_avatar_iqs`] with a recording seam; every send
    /// is acked with an empty `<iq type='result'/>`.
    async fn record_publish(
        data: &[u8],
        mime: &str,
        width: u32,
        height: u32,
    ) -> (Result<String, WaddleError>, Vec<Element>) {
        let sent = RefCell::new(Vec::new());
        let result = publish_avatar_iqs(data, mime, width, height, |iq| {
            sent.borrow_mut().push(iq);
            async { Ok(iq_result()) }
        })
        .await;
        (result, sent.into_inner())
    }

    #[tokio::test]
    async fn publish_sends_data_then_metadata_at_sha1_item_id() {
        let data = b"hello".as_slice();
        let (result, sent) = record_publish(data, "image/png", 64, 48).await;
        let published_id = result.expect("publish succeeds");
        assert_eq!(sent.len(), 2);

        // First on the wire MUST be the data item (XEP-0084 §3.2).
        let item_id = compute_avatar_item_id(data);
        // The caller gets the published item id, for §4.2 known-id revalidation.
        assert_eq!(published_id, item_id.to_string());
        let data_item = publish_item(&sent[0], NS_AVATAR_DATA);
        assert_eq!(data_item.attr("id"), Some(item_id.as_str()));
        assert_eq!(
            data_item
                .get_child("data", NS_AVATAR_DATA)
                .expect("data payload")
                .text(),
            "aGVsbG8="
        );

        // Then the metadata item with the REQUIRED info attributes.
        let meta_item = publish_item(&sent[1], NS_AVATAR_METADATA);
        assert_eq!(meta_item.attr("id"), Some(item_id.as_str()));
        let info = meta_item
            .get_child("metadata", NS_AVATAR_METADATA)
            .and_then(|metadata| metadata.get_child("info", NS_AVATAR_METADATA))
            .expect("info");
        assert_eq!(info.attr("bytes"), Some("5"));
        assert_eq!(info.attr("id"), Some(item_id.as_str()));
        assert_eq!(info.attr("type"), Some("image/png"));
        assert_eq!(info.attr("width"), Some("64"));
        assert_eq!(info.attr("height"), Some("48"));
    }

    #[tokio::test]
    async fn publish_omits_zero_dimensions() {
        let (result, sent) = record_publish(b"hello", "image/png", 0, 0).await;
        result.expect("publish succeeds");
        let info = publish_item(&sent[1], NS_AVATAR_METADATA)
            .get_child("metadata", NS_AVATAR_METADATA)
            .and_then(|metadata| metadata.get_child("info", NS_AVATAR_METADATA))
            .expect("info");
        assert_eq!(info.attr("width"), None);
        assert_eq!(info.attr("height"), None);
    }

    #[tokio::test]
    async fn publish_stops_before_metadata_when_data_publish_fails() {
        let sent = RefCell::new(Vec::new());
        let result = publish_avatar_iqs(b"hello", "image/png", 0, 0, |iq| {
            sent.borrow_mut().push(iq);
            async {
                Err(WaddleError::Stanza {
                    condition: "forbidden".to_string(),
                    text: None,
                })
            }
        })
        .await;
        assert!(matches!(result, Err(WaddleError::Stanza { .. })));
        // The metadata item was never sent: a subscriber can never see
        // metadata describing bytes that are not retrievable.
        assert_eq!(sent.into_inner().len(), 1);
    }

    #[tokio::test]
    async fn publish_rejects_empty_data_and_mime_before_sending() {
        let (result, sent) = record_publish(b"", "image/png", 0, 0).await;
        assert_eq!(result.unwrap_err(), WaddleError::InvalidArgument);
        assert!(sent.is_empty());

        let (result, sent) = record_publish(b"hello", "  ", 0, 0).await;
        assert_eq!(result.unwrap_err(), WaddleError::InvalidArgument);
        assert!(sent.is_empty());
    }

    /// XEP-0084 §5.1 MUST: the published image is PNG. The FFI is the
    /// conformance boundary, so any other MIME type is refused before
    /// a stanza is built.
    #[tokio::test]
    async fn publish_rejects_non_png_mime_before_sending() {
        for mime in ["image/jpeg", "image/webp", "image/PNG", "text/plain"] {
            let (result, sent) = record_publish(b"hello", mime, 0, 0).await;
            assert_eq!(
                result.unwrap_err(),
                WaddleError::InvalidArgument,
                "mime {mime:?} must be rejected"
            );
            assert!(sent.is_empty());
        }
    }

    /// §4.2.1 `<info/>` width/height are `xs:unsignedShort`: values the
    /// wire type cannot carry are rejected, never clamped (a clamped
    /// dimension would advertise geometry the bytes do not have).
    #[tokio::test]
    async fn publish_rejects_dimensions_beyond_unsigned_short() {
        let (result, sent) = record_publish(b"hello", "image/png", 65_536, 64).await;
        assert_eq!(result.unwrap_err(), WaddleError::InvalidArgument);
        assert!(sent.is_empty());

        let (result, sent) = record_publish(b"hello", "image/png", 64, 65_536).await;
        assert_eq!(result.unwrap_err(), WaddleError::InvalidArgument);
        assert!(sent.is_empty());

        let (result, sent) = record_publish(b"hello", "image/png", 65_535, 65_535).await;
        result.expect("boundary dimensions accepted");
        assert_eq!(sent.len(), 2);
    }

    #[test]
    fn disable_avatar_publishes_empty_metadata_at_current() {
        let iq = waddle_xmpp_client::avatar::build_disable_avatar_iq();
        let item = publish_item(&iq, NS_AVATAR_METADATA);
        assert_eq!(item.attr("id"), Some(AVATAR_REMOVE_ITEM_ID));
        let metadata = item
            .get_child("metadata", NS_AVATAR_METADATA)
            .expect("metadata");
        assert_eq!(metadata.children().count(), 0);
    }

    #[tokio::test]
    async fn publish_avatar_requires_connection() {
        let client = offline_client();
        assert_eq!(
            client
                .publish_avatar(b"hello".to_vec(), "image/png".to_string(), 0, 0)
                .await
                .unwrap_err(),
            WaddleError::NotConnected
        );
    }

    #[tokio::test]
    async fn disable_avatar_requires_connection() {
        let client = offline_client();
        assert_eq!(
            client.disable_avatar().await.unwrap_err(),
            WaddleError::NotConnected
        );
    }
}

// ── XEP-0292 vCard4 ──────────────────────────────────────────────────

mod xep0292 {
    use super::*;

    pub(super) fn full_vcard() -> WaddleVCard4 {
        WaddleVCard4 {
            full_name: Some("Juliet Capulet".to_string()),
            nickname: Some("Juliet".to_string()),
            pronouns: Some("she/her".to_string()),
            note: Some("Star-crossed".to_string()),
            url: Some("https://juliet.example.com".to_string()),
            photo_uri: Some("cid:juliet-avatar@example.com".to_string()),
        }
    }

    #[test]
    fn vcard_round_trips_through_core_projection() {
        let core = vcard4_to_core(full_vcard());
        assert_eq!(core.full_name.as_deref(), Some("Juliet Capulet"));
        assert_eq!(core.pronouns.as_deref(), Some("she/her"));
        let back = vcard4_from_core(core);
        assert_eq!(back.nickname.as_deref(), Some("Juliet"));
        assert_eq!(back.note.as_deref(), Some("Star-crossed"));
        assert_eq!(back.url.as_deref(), Some("https://juliet.example.com"));
        assert_eq!(
            back.photo_uri.as_deref(),
            Some("cid:juliet-avatar@example.com")
        );
    }

    #[test]
    fn publish_wire_shape_carries_every_property_at_current() {
        let iq = waddle_xmpp_client::xep::xep0292::build_publish_vcard4_iq(
            &vcard4_to_core(full_vcard()),
            "req-1",
        );
        let item = publish_item(&iq, "urn:xmpp:vcard4");
        assert_eq!(item.attr("id"), Some("current"));
        let vcard = item.get_child("vcard", NS_VCARD4).expect("vcard payload");
        let parsed = parse_vcard4_element(vcard);
        assert_eq!(parsed.full_name.as_deref(), Some("Juliet Capulet"));
        assert_eq!(parsed.pronouns.as_deref(), Some("she/her"));
        assert_eq!(
            parsed.photo_uri.as_deref(),
            Some("cid:juliet-avatar@example.com")
        );
    }

    #[tokio::test]
    async fn fetch_vcard4_rejects_invalid_jid() {
        let client = offline_client();
        assert_eq!(
            client
                .fetch_vcard4("not a jid".to_string())
                .await
                .unwrap_err(),
            WaddleError::InvalidJid
        );
    }

    #[tokio::test]
    async fn fetch_and_publish_require_connection() {
        let client = offline_client();
        assert_eq!(
            client
                .fetch_vcard4("juliet@waddle.test".to_string())
                .await
                .unwrap_err(),
            WaddleError::NotConnected
        );
        assert_eq!(
            client.publish_vcard4(full_vcard()).await.unwrap_err(),
            WaddleError::NotConnected
        );
    }
}

// ── XEP-0107 user mood ───────────────────────────────────────────────

mod xep0107 {
    use super::*;

    #[test]
    fn publish_wire_shape_nests_kind_and_text() {
        let iq = build_publish_mood_iq("mood-req", "happy", Some("feeling good"));
        assert_eq!(iq.attr("id"), Some("mood-req"));
        let mood = publish_item(&iq, NS_MOOD)
            .get_child("mood", NS_MOOD)
            .expect("mood payload");
        assert!(mood.get_child("happy", NS_MOOD).is_some());
        assert_eq!(
            mood.get_child("text", NS_MOOD).map(Element::text),
            Some("feeling good".to_string())
        );
    }

    #[test]
    fn retract_wire_shape_publishes_empty_mood() {
        let iq = build_retract_mood_iq("mood-retract-req");
        assert_eq!(iq.attr("id"), Some("mood-retract-req"));
        let mood = publish_item(&iq, NS_MOOD)
            .get_child("mood", NS_MOOD)
            .expect("mood payload");
        assert_eq!(mood.children().count(), 0);
    }

    #[test]
    fn mood_projection_maps_core_fields() {
        let mood = mood_from_core(UserMood {
            mood: "happy".to_string(),
            text: Some("!".to_string()),
        });
        assert_eq!(mood.kind, "happy");
        assert_eq!(mood.text.as_deref(), Some("!"));
    }

    #[tokio::test]
    async fn publish_mood_rejects_invalid_kind_before_connecting() {
        let client = offline_client();
        // "euphoric" is shape-valid but outside the closed §3 registry;
        // "text" is the annotation element, never a kind; "2fast" is
        // not a valid NCName start.
        for kind in [
            "",
            "  ",
            "Happy",
            "not a mood",
            "<mood/>",
            "euphoric",
            "text",
            "2fast",
        ] {
            assert_eq!(
                client
                    .publish_mood(kind.to_string(), None)
                    .await
                    .unwrap_err(),
                WaddleError::InvalidArgument,
                "kind {kind:?} must be rejected"
            );
        }
    }

    #[tokio::test]
    async fn publish_and_retract_require_connection() {
        let client = offline_client();
        assert_eq!(
            client
                .publish_mood("happy".to_string(), Some("!".to_string()))
                .await
                .unwrap_err(),
            WaddleError::NotConnected
        );
        assert_eq!(
            client.retract_mood().await.unwrap_err(),
            WaddleError::NotConnected
        );
    }
}

// ── XEP-0108 user activity ───────────────────────────────────────────

mod xep0108 {
    use super::*;

    #[test]
    fn publish_wire_shape_nests_specific_inside_general() {
        let iq = build_publish_activity_iq(
            "activity-req",
            "working",
            Some("coding"),
            Some("rewriting waddle"),
            None,
        );
        assert_eq!(iq.attr("id"), Some("activity-req"));
        let activity = publish_item(&iq, NS_ACTIVITY)
            .get_child("activity", NS_ACTIVITY)
            .expect("activity payload");
        let general = activity
            .get_child("working", NS_ACTIVITY)
            .expect("general category");
        assert!(general.get_child("coding", NS_ACTIVITY).is_some());
        assert_eq!(
            activity.get_child("text", NS_ACTIVITY).map(Element::text),
            Some("rewriting waddle".to_string())
        );
    }

    #[test]
    fn retract_wire_shape_publishes_empty_activity() {
        let iq = build_retract_activity_iq("activity-retract-req");
        assert_eq!(iq.attr("id"), Some("activity-retract-req"));
        let activity = publish_item(&iq, NS_ACTIVITY)
            .get_child("activity", NS_ACTIVITY)
            .expect("activity payload");
        assert_eq!(activity.children().count(), 0);
    }

    #[test]
    fn activity_projection_maps_core_fields() {
        let activity = activity_from_core(UserActivity {
            activity: "working".to_string(),
            specific: Some("coding".to_string()),
            text: None,
        });
        assert_eq!(activity.general, "working");
        assert_eq!(activity.specific.as_deref(), Some("coding"));
        assert_eq!(activity.text, None);
    }

    #[tokio::test]
    async fn publish_activity_rejects_invalid_names_before_connecting() {
        let client = offline_client();
        // The general category is a CLOSED 12-entry registry: shape-valid
        // strings outside it (e.g. "euphoric") are refused too.
        for general in ["", "no way", "euphoric", "text"] {
            assert_eq!(
                client
                    .publish_activity(general.to_string(), None, None, None)
                    .await
                    .unwrap_err(),
                WaddleError::InvalidArgument,
                "general {general:?} must be rejected"
            );
        }
        // The specific is free-form but must be a wire-safe element
        // name (NCName start) and must not shadow `<text/>`.
        for specific in ["no way", "2fast", "-lane", "text"] {
            assert_eq!(
                client
                    .publish_activity(
                        "working".to_string(),
                        Some(specific.to_string()),
                        None,
                        None
                    )
                    .await
                    .unwrap_err(),
                WaddleError::InvalidArgument,
                "specific {specific:?} must be rejected"
            );
        }
    }

    #[tokio::test]
    async fn publish_and_retract_require_connection() {
        let client = offline_client();
        assert_eq!(
            client
                .publish_activity(
                    "working".to_string(),
                    Some("coding".to_string()),
                    None,
                    None
                )
                .await
                .unwrap_err(),
            WaddleError::NotConnected
        );
        assert_eq!(
            client.retract_activity().await.unwrap_err(),
            WaddleError::NotConnected
        );
    }
}

// ── XEP-0118 user tune ───────────────────────────────────────────────

mod xep0118 {
    use super::*;

    #[test]
    fn publish_wire_shape_carries_every_field() {
        let iq = build_publish_tune_iq("tune-req", &tune_to_core(full_tune()));
        assert_eq!(iq.attr("id"), Some("tune-req"));
        let payload = publish_item(&iq, NS_TUNE)
            .get_child("tune", NS_TUNE)
            .expect("tune payload");
        let text_of = |name: &str| payload.get_child(name, NS_TUNE).map(Element::text);
        assert_eq!(text_of("artist"), Some("The Beatles".to_string()));
        assert_eq!(text_of("title"), Some("Come Together".to_string()));
        assert_eq!(text_of("source"), Some("Abbey Road".to_string()));
        assert_eq!(text_of("track"), Some("1".to_string()));
        assert_eq!(
            text_of("uri"),
            Some("https://music.example.com/abbey-road/1".to_string())
        );
        assert_eq!(text_of("length"), Some("259".to_string()));
        assert_eq!(text_of("rating"), Some("9".to_string()));
    }

    #[test]
    fn retract_wire_shape_publishes_empty_tune() {
        let iq = build_retract_tune_iq("tune-retract-req");
        assert_eq!(iq.attr("id"), Some("tune-retract-req"));
        let tune = publish_item(&iq, NS_TUNE)
            .get_child("tune", NS_TUNE)
            .expect("tune payload");
        assert_eq!(tune.children().count(), 0);
    }

    #[test]
    fn rating_clamps_into_xep0118_interval() {
        let rate = |rating| {
            tune_to_core(WaddleTune {
                rating: Some(rating),
                ..full_tune()
            })
            .rating
        };
        assert_eq!(rate(0), Some(1));
        assert_eq!(rate(1), Some(1));
        assert_eq!(rate(10), Some(10));
        assert_eq!(rate(200), Some(10));
        assert_eq!(
            tune_to_core(WaddleTune {
                rating: None,
                ..full_tune()
            })
            .rating,
            None
        );
    }

    /// The schema types `<length/>` as `xs:unsignedShort`: seconds
    /// beyond 65535 are clamped to the wire type's ceiling.
    #[test]
    fn length_clamps_into_unsigned_short_range() {
        let length_of = |length| {
            tune_to_core(WaddleTune {
                length_seconds: Some(length),
                ..full_tune()
            })
            .length
        };
        assert_eq!(length_of(0), Some(0));
        assert_eq!(length_of(259), Some(259));
        assert_eq!(length_of(65_535), Some(65_535));
        assert_eq!(length_of(65_536), Some(65_535));
        assert_eq!(length_of(u32::MAX), Some(65_535));
        assert_eq!(
            tune_to_core(WaddleTune {
                length_seconds: None,
                ..full_tune()
            })
            .length,
            None
        );
    }

    #[test]
    fn tune_projection_round_trips_core_fields() {
        let back = tune_from_core(tune_to_core(full_tune()));
        assert_eq!(back.artist.as_deref(), Some("The Beatles"));
        assert_eq!(back.length_seconds, Some(259));
        assert_eq!(back.rating, Some(9));
    }

    #[test]
    fn empty_tune_is_detected() {
        let empty = WaddleTune {
            artist: None,
            title: None,
            source: None,
            track: None,
            uri: None,
            length_seconds: None,
            rating: None,
        };
        assert!(tune_is_empty(&empty));
        assert!(!tune_is_empty(&full_tune()));
    }

    #[tokio::test]
    async fn publish_tune_rejects_empty_payload_before_connecting() {
        let client = offline_client();
        let empty = WaddleTune {
            artist: None,
            title: None,
            source: None,
            track: None,
            uri: None,
            length_seconds: None,
            rating: None,
        };
        assert_eq!(
            client.publish_tune(empty).await.unwrap_err(),
            WaddleError::InvalidArgument
        );
    }

    #[tokio::test]
    async fn publish_and_retract_require_connection() {
        let client = offline_client();
        assert_eq!(
            client.publish_tune(full_tune()).await.unwrap_err(),
            WaddleError::NotConnected
        );
        assert_eq!(
            client.retract_tune().await.unwrap_err(),
            WaddleError::NotConnected
        );
    }
}

// ── Element-name gate + PEP profile snapshot ─────────────────────────

mod validation {
    use super::*;

    #[test]
    fn element_name_gate_accepts_registry_style_names() {
        for name in ["happy", "in_love", "on-a-trip", "working", "day_off", "x2"] {
            require_pep_element_name(name).expect("registry-style name accepted");
        }
    }

    #[test]
    fn element_name_gate_rejects_wire_breaking_names() {
        // "2fast" / "-lane" fail the NCName start rule (an element name
        // must not begin with a digit or hyphen).
        for name in [
            "",
            " ",
            "Happy",
            "a b",
            "mood/>",
            "ünïcode",
            "<x",
            "2fast",
            "-lane",
        ] {
            assert_eq!(
                require_pep_element_name(name).unwrap_err(),
                WaddleError::InvalidArgument,
                "name {name:?} must be rejected"
            );
        }
    }

    /// The registries are CLOSED sets mirroring the server's typed
    /// enums: 84 XEP-0107 §3 moods, 12 XEP-0108 §3.1 generals.
    #[test]
    fn registries_pin_the_closed_sets() {
        assert_eq!(MOOD_KINDS.len(), 84);
        assert_eq!(GENERAL_ACTIVITIES.len(), 12);
        for kind in MOOD_KINDS {
            require_mood_kind(kind).expect("registry mood accepted");
            require_pep_element_name(kind).expect("registry mood is wire-safe");
        }
        for general in GENERAL_ACTIVITIES {
            require_activity_general(general).expect("registry general accepted");
            require_pep_element_name(general).expect("registry general is wire-safe");
        }
    }

    #[test]
    fn mood_kind_gate_is_registry_membership() {
        require_mood_kind("happy").expect("registry kind accepted");
        for kind in ["euphoric", "text", "2fast", ""] {
            assert_eq!(
                require_mood_kind(kind).unwrap_err(),
                WaddleError::InvalidArgument,
                "kind {kind:?} must be rejected"
            );
        }
    }

    #[test]
    fn activity_gates_split_registry_general_from_free_form_specific() {
        require_activity_general("working").expect("registry general accepted");
        for general in ["euphoric", "coding", "text", ""] {
            assert_eq!(
                require_activity_general(general).unwrap_err(),
                WaddleError::InvalidArgument,
                "general {general:?} must be rejected"
            );
        }
        // Specifics are extensible: any wire-safe name except "text".
        require_activity_specific("coding").expect("free-form specific accepted");
        require_activity_specific("day_off").expect("free-form specific accepted");
        for specific in ["text", "2fast", "-lane", ""] {
            assert_eq!(
                require_activity_specific(specific).unwrap_err(),
                WaddleError::InvalidArgument,
                "specific {specific:?} must be rejected"
            );
        }
    }

    /// RFC 6120 §8.2.3: each IQ request gets a fresh id — two builds
    /// mint two different request ids, so a slow reply can never
    /// resolve a later request's waiter.
    #[test]
    fn minted_request_ids_are_unique_per_build() {
        let first = build_publish_mood_iq(&mint_request_id(), "happy", None);
        let second = build_publish_mood_iq(&mint_request_id(), "happy", None);
        let first_id = first.attr("id").expect("id stamped");
        let second_id = second.attr("id").expect("id stamped");
        assert_ne!(first_id, second_id);
        assert_ne!(mint_request_id(), mint_request_id());
    }

    #[tokio::test]
    async fn fetch_user_pep_profile_rejects_invalid_jid() {
        let client = offline_client();
        assert_eq!(
            client
                .fetch_user_pep_profile("not a jid".to_string())
                .await
                .unwrap_err(),
            WaddleError::InvalidJid
        );
    }

    #[tokio::test]
    async fn fetch_user_pep_profile_requires_connection() {
        let client = offline_client();
        assert_eq!(
            client
                .fetch_user_pep_profile("juliet@waddle.test".to_string())
                .await
                .unwrap_err(),
            WaddleError::NotConnected
        );
    }

    // ── XEP-0108: the account's own activity, looked up strictly ──────

    /// An XEP-0060 items result for the activity node, holding `payload`
    /// as its one item, or no item at all.
    fn activity_lookup_reply(payload: Option<Element>) -> Element {
        let items = Element::builder("items", NS_PUBSUB)
            .attr(minidom::rxml::xml_ncname!("node").to_owned(), NS_ACTIVITY);
        let items = match payload {
            Some(payload) => items.append(
                Element::builder("item", NS_PUBSUB)
                    .attr(minidom::rxml::xml_ncname!("id").to_owned(), "current")
                    .append(payload)
                    .build(),
            ),
            None => items,
        };
        Element::builder("iq", NS_CLIENT)
            .attr(minidom::rxml::xml_ncname!("type").to_owned(), "result")
            .attr(minidom::rxml::xml_ncname!("id").to_owned(), "a1")
            .append(
                Element::builder("pubsub", NS_PUBSUB)
                    .append(items.build())
                    .build(),
            )
            .build()
    }

    fn stanza_error(condition: &str) -> ClientError {
        ClientError::StanzaError(StanzaError {
            error_type: StanzaErrorType::Cancel,
            condition: condition.to_owned(),
            text: None,
            application_condition: None,
        })
    }

    #[test]
    fn own_activity_lookup_returns_the_published_activity() {
        let reply = activity_lookup_reply(Some(
            Element::builder("activity", NS_ACTIVITY)
                .append(
                    Element::builder("talking", NS_ACTIVITY)
                        .append(Element::builder("on_the_phone", NS_ACTIVITY).build())
                        .build(),
                )
                .build(),
        ));
        let activity = own_activity_from_lookup(Ok(reply))
            .expect("lookup succeeded")
            .expect("activity present");
        assert_eq!(activity.general, "talking");
        assert_eq!(activity.specific.as_deref(), Some("on_the_phone"));
    }

    #[test]
    fn own_activity_lookup_confirms_none_for_a_retracted_or_unpublished_node() {
        // XEP-0108: an empty <activity/> is the retracted state.
        let retracted =
            activity_lookup_reply(Some(Element::builder("activity", NS_ACTIVITY).build()));
        assert!(own_activity_from_lookup(Ok(retracted)).unwrap().is_none());
        assert!(own_activity_from_lookup(Ok(activity_lookup_reply(None)))
            .unwrap()
            .is_none());
        assert!(
            own_activity_from_lookup(Err(stanza_error(STANZA_CONDITION_ITEM_NOT_FOUND)))
                .unwrap()
                .is_none()
        );
    }

    /// A caller that must not overwrite an in-call activity needs a
    /// failed lookup to be an error, never "no activity".
    #[test]
    fn own_activity_lookup_that_fails_is_an_error() {
        assert_eq!(
            own_activity_from_lookup(Err(ClientError::IqTimeout {
                timeout: std::time::Duration::from_secs(30),
            }))
            .unwrap_err(),
            WaddleError::Timeout
        );
        assert!(matches!(
            own_activity_from_lookup(Err(stanza_error("forbidden"))).unwrap_err(),
            WaddleError::Stanza { .. }
        ));
    }

    // ── XEP-0292: the account's own vCard4, looked up strictly ────────

    /// An XEP-0060 items result for the vCard4 node, holding `vcard` as
    /// its one item, or no item at all.
    fn vcard4_lookup_reply(vcard: Option<Element>) -> Element {
        let items = Element::builder("items", NS_PUBSUB).attr(
            minidom::rxml::xml_ncname!("node").to_owned(),
            PEP_NODE_VCARD4,
        );
        let items = match vcard {
            Some(vcard) => items.append(
                Element::builder("item", NS_PUBSUB)
                    .attr(minidom::rxml::xml_ncname!("id").to_owned(), "current")
                    .append(vcard)
                    .build(),
            ),
            None => items,
        };
        Element::builder("iq", NS_CLIENT)
            .attr(minidom::rxml::xml_ncname!("type").to_owned(), "result")
            .append(
                Element::builder("pubsub", NS_PUBSUB)
                    .append(items.build())
                    .build(),
            )
            .build()
    }

    #[test]
    fn own_vcard4_lookup_returns_the_published_vcard() {
        // The vCard exactly as the publish builder puts it on the wire.
        let published = waddle_xmpp_client::xep::xep0292::build_publish_vcard4_iq(
            &vcard4_to_core(super::xep0292::full_vcard()),
            "req-1",
        );
        let vcard = publish_item(&published, PEP_NODE_VCARD4)
            .get_child("vcard", NS_VCARD4)
            .expect("vcard payload")
            .clone();
        let found = own_vcard4_from_lookup(Ok(vcard4_lookup_reply(Some(vcard))))
            .expect("lookup succeeded")
            .expect("vcard present");
        assert_eq!(found.full_name.as_deref(), Some("Juliet Capulet"));
        assert_eq!(found.photo_uri, super::xep0292::full_vcard().photo_uri);
    }

    #[test]
    fn own_vcard4_lookup_confirms_none_for_an_unpublished_node() {
        assert!(own_vcard4_from_lookup(Ok(vcard4_lookup_reply(None)))
            .unwrap()
            .is_none());
        assert!(
            own_vcard4_from_lookup(Err(stanza_error(STANZA_CONDITION_ITEM_NOT_FOUND)))
                .unwrap()
                .is_none()
        );
    }

    /// Publishing replaces the whole vCard, so an editor must be able
    /// to tell "no vCard" from "could not look it up".
    #[test]
    fn own_vcard4_lookup_that_fails_is_an_error() {
        assert_eq!(
            own_vcard4_from_lookup(Err(ClientError::IqTimeout {
                timeout: std::time::Duration::from_secs(30),
            }))
            .unwrap_err(),
            WaddleError::Timeout
        );
        assert!(matches!(
            own_vcard4_from_lookup(Err(stanza_error("internal-server-error"))).unwrap_err(),
            WaddleError::Stanza { .. }
        ));
    }

    /// Remote-name resolution backs off longer after a refusal than
    /// after a miss, so the lookup must tell them apart.
    #[test]
    fn remote_vcard4_refusals_stay_typed_while_absence_is_none() {
        for condition in ["forbidden", "service-unavailable"] {
            assert_eq!(
                own_vcard4_from_lookup(Err(stanza_error(condition))).unwrap_err(),
                WaddleError::Stanza {
                    condition: condition.to_string(),
                    text: None,
                }
            );
        }
        assert!(
            own_vcard4_from_lookup(Err(stanza_error(STANZA_CONDITION_ITEM_NOT_FOUND)))
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn fetch_remote_vcard4_validates_and_requires_connection() {
        let client = offline_client();
        assert_eq!(
            client
                .fetch_remote_vcard4("not a jid".to_string())
                .await
                .unwrap_err(),
            WaddleError::InvalidJid
        );
        assert_eq!(
            client
                .fetch_remote_vcard4("juliet@waddle.test".to_string())
                .await
                .unwrap_err(),
            WaddleError::NotConnected
        );
    }

    #[tokio::test]
    async fn fetch_own_vcard4_requires_connection() {
        assert_eq!(
            offline_client().fetch_own_vcard4().await.unwrap_err(),
            WaddleError::NotConnected
        );
    }

    #[tokio::test]
    async fn fetch_own_activity_requires_connection() {
        assert_eq!(
            offline_client().fetch_own_activity().await.unwrap_err(),
            WaddleError::NotConnected
        );
    }
}
