//! Room-presence recognition and conversion into typed messaging events.

use chrono::{DateTime, Utc};
use minidom::Element;
use xmpp_parsers::presence::{Presence, Show, Type as PresenceType};

use super::namespaces::{
    build_idle_element, NS_CLIENT, NS_HATS, NS_IDLE, NS_JINGLE_RTP, NS_MUC_USER, NS_MUJI,
    NS_VCARD_UPDATE, NS_WADDLE_IN_CALL,
};
use super::types::{
    InboundPresence, MucAffiliation, MucRole, MucStatus, MujiPresence, PresenceHat,
};

pub(super) fn parse_presence(el: &Element) -> InboundPresence {
    let from = el.attr("from").map(String::from);
    let to = el.attr("to").map(String::from);
    let presence_type = el.attr("type").map(String::from);
    let status = el.get_child("status", NS_CLIENT).map(|e| e.text());
    let show = el.get_child("show", NS_CLIENT).map(|e| e.text());

    // XEP-0317: Hats
    let hats = el
        .get_child("hats", NS_HATS)
        .map(|hats_el| {
            hats_el
                .children()
                .filter(|c| c.name() == "hat")
                .filter_map(|hat| {
                    let uri = hat.attr("uri")?.to_string();
                    let title = hat.attr("title")?.to_string();
                    Some(PresenceHat { uri, title })
                })
                .collect()
        })
        .unwrap_or_default();
    let display_name = crate::xep::xep0172::parse_nick(el);
    let muc_x = el.get_child("x", NS_MUC_USER);
    let muc_item = muc_x.and_then(|x| x.get_child("item", NS_MUC_USER));
    let muc_affiliation = muc_item
        .and_then(|item| item.attr("affiliation"))
        .and_then(MucAffiliation::from_attr);
    let muc_role = muc_item
        .and_then(|item| item.attr("role"))
        .and_then(MucRole::from_attr);
    let muc_jid = muc_item
        .and_then(|item| item.attr("jid"))
        .map(str::to_string);
    // XEP-0045 §7.2.2 self-presence (110) and the other muc#user
    // status codes.
    let muc_status = muc_status_codes(muc_x);
    // XEP-0045 §10.9: a destroyed room removes each occupant with one
    // unavailable presence whose `muc#user` payload carries `<destroy/>`.
    let muc_destroyed = muc_x.is_some_and(|x| x.has_child("destroy", NS_MUC_USER));
    let vcard_avatar = el
        .get_child("x", NS_VCARD_UPDATE)
        .and_then(|x| x.get_child("photo", NS_VCARD_UPDATE))
        .map(|photo| photo.text())
        .filter(|hash| !hash.is_empty());

    // XEP-0272 Muji presence: `<muji xmlns='urn:xmpp:jingle:muji:0'/>`
    // with optional `<preparing/>` and/or `<content/>` children.
    // Active = has at least one `<content/>` (XEP-0272 §Joining).
    // Absent = the occupant has left the call (XEP-0272 §Leaving).
    let muji = el.get_child("muji", NS_MUJI).map(|muji_el| {
        let preparing = muji_el
            .children()
            .any(|c| c.name() == "preparing" && c.ns() == NS_MUJI);
        let mut active = false;
        let mut audio = false;
        let mut video = false;
        for content in muji_el
            .children()
            .filter(|c| c.name() == "content" && c.ns() == NS_MUJI)
        {
            active = true;
            for media in muji_content_media(content) {
                match media {
                    "audio" => audio = true,
                    "video" => video = true,
                    _ => {}
                }
            }
        }
        MujiPresence {
            preparing,
            active,
            audio,
            video,
        }
    });

    // Waddle in-call presence state (#1029 raised hand / #1030 mute): an
    // `<in-call xmlns='urn:waddle:in-call:0'>` sibling of `<muji/>` whose
    // marker children advertise each sub-state. A missing child (or a
    // missing `<in-call/>`) means that sub-state is off.
    let in_call = el.get_child("in-call", NS_WADDLE_IN_CALL);
    let in_call_has = |name: &str| {
        in_call.is_some_and(|el| {
            el.children()
                .any(|c| c.name() == name && c.ns() == NS_WADDLE_IN_CALL)
        })
    };
    let hand_raised = in_call_has("hand-raised");
    let muted = in_call_has("muted");

    // XEP-0319 Last User Interaction: `<idle xmlns='urn:xmpp:idle:1' since='…'/>`.
    // Parsed once here into a typed instant (typed-payloads hard rule); a missing
    // or malformed xs:dateTime degrades to `None` rather than flowing past the
    // boundary as an unvalidated string. Re-serialized only at the JS boundary.
    let idle_since = el
        .get_child("idle", NS_IDLE)
        .and_then(|idle| idle.attr("since"))
        .and_then(|since| since.parse::<DateTime<Utc>>().ok());

    // RFC 6120 §8.3: an error presence (rejected MUC join, bounced
    // directed presence) carries an `<error/>` child. Parse it once here
    // so consumers get a typed StanzaError instead of re-walking the XML.
    let error =
        (presence_type.as_deref() == Some("error")).then(|| crate::error::parse_stanza_error(el));

    InboundPresence {
        from,
        to,
        presence_type,
        status,
        show,
        hats,
        display_name,
        muc_affiliation,
        muc_role,
        muc_jid,
        muc_status,
        muc_destroyed,
        vcard_avatar,
        muji,
        hand_raised,
        muted,
        idle_since,
        error,
    }
}

/// The `<status code='…'/>` children of a `muc#user` payload. Unknown
/// codes are preserved via `MucStatus::Other`; unparseable ones dropped.
pub(in crate::messaging) fn muc_status_codes(muc_x: Option<&Element>) -> Vec<MucStatus> {
    muc_x
        .map(|x| {
            x.children()
                .filter(|child| child.name() == "status" && child.ns() == NS_MUC_USER)
                .filter_map(|status| status.attr("code"))
                .filter_map(|code| code.parse::<u16>().ok())
                .map(MucStatus::from_code)
                .collect()
        })
        .unwrap_or_default()
}

fn muji_content_media(content: &Element) -> impl Iterator<Item = &str> {
    content
        .get_child("description", NS_JINGLE_RTP)
        .and_then(|description| description.attr("media"))
        .into_iter()
}

/// Parse an RFC 6121 `<show>` token into the typed [`Show`]. This is the
/// single point where the untyped wire / JS token becomes typed; the native
/// and wasm `send_presence` boundaries convert their `&str` / `String` here
/// before handing a typed `Option<Show>` to [`build_presence_stanza`]. An
/// unknown token yields `None` (plain Available) so an invalid value never
/// reaches the wire.
#[must_use]
pub fn parse_show(token: &str) -> Option<Show> {
    match token {
        "away" => Some(Show::Away),
        "chat" => Some(Show::Chat),
        "dnd" => Some(Show::Dnd),
        "xa" => Some(Show::Xa),
        _ => None,
    }
}

/// Build the user's own outbound presence (RFC 6121 §4.7) as a typed
/// [`xmpp_parsers::presence::Presence`]. `show` is the typed availability state (or
/// `None` for plain Available); `status` is an optional free-text `<status>`
/// line; `idle_since` is the typed XEP-0319 last-interaction instant, present
/// only on an auto-away presence and `None` on a return-from-idle (RFC 6121 /
/// XEP-0319: returning omits the `<idle/>`). The presence advertises XEP-0115
/// caps.
///
/// Protocol data stays typed at this boundary (per the CLAUDE.md
/// typed-payloads rule): `show` is `Option<Show>` and `idle_since` is
/// `Option<DateTime<Utc>>`, not raw tokens. Shared by the native
/// [`super::MessagingExt::send_presence`] and the wasm `send_presence` binding;
/// the caller serialises to an [`Element`] at the I/O boundary (`send_stanza`).
#[must_use]
pub fn build_presence_stanza(
    status: Option<&str>,
    show: Option<Show>,
    idle_since: Option<DateTime<Utc>>,
) -> Presence {
    let mut presence = Presence::new(PresenceType::None);
    presence.show = show;
    if let Some(text) = status {
        presence
            .statuses
            .insert(xmpp_parsers::message::Lang::new(), text.to_string());
    }
    // XEP-0319 idle is orthogonal to the Show and rides any presence; omit it
    // entirely when the user is back (no `<idle/>` means "interacting now").
    if let Some(since) = idle_since {
        presence.payloads.push(build_idle_element(since));
    }
    presence
        .payloads
        .push(crate::caps::build_client_caps_element());
    presence
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_presence_extracts_stanza_error_from_error_presence() {
        use crate::error::StanzaErrorType;
        const NS_STANZAS: &str = "urn:ietf:params:xml:ns:xmpp-stanzas";
        let el = Element::builder("presence", "jabber:client")
            .attr(
                minidom::rxml::xml_ncname!("from").to_owned(),
                "room@muc.example.com/nick",
            )
            .attr(minidom::rxml::xml_ncname!("type").to_owned(), "error")
            .append(
                Element::builder("error", "jabber:client")
                    .attr(minidom::rxml::xml_ncname!("type").to_owned(), "auth")
                    .append(Element::builder("registration-required", NS_STANZAS).build())
                    .append(
                        Element::builder("text", NS_STANZAS)
                            .append("Members only")
                            .build(),
                    )
                    .build(),
            )
            .build();
        let presence = parse_presence(&el);
        let error = presence.error.expect("error presence carries StanzaError");
        assert_eq!(error.condition, "registration-required");
        assert_eq!(error.error_type, StanzaErrorType::Auth);
        assert_eq!(error.text.as_deref(), Some("Members only"));
    }

    #[test]
    fn parse_presence_leaves_error_empty_for_non_error_presence() {
        let el = Element::builder("presence", "jabber:client")
            .attr(
                minidom::rxml::xml_ncname!("from").to_owned(),
                "room@muc.example.com/nick",
            )
            .build();
        assert_eq!(parse_presence(&el).error, None);
    }

    #[test]
    fn builds_presence_with_show_status_and_caps() {
        let presence = build_presence_stanza(Some("Out for lunch"), Some(Show::Away), None);
        assert_eq!(presence.type_, PresenceType::None);
        assert_eq!(presence.show, Some(Show::Away));
        assert_eq!(
            presence
                .statuses
                .get(&xmpp_parsers::message::Lang::new())
                .map(String::as_str),
            Some("Out for lunch")
        );
        assert!(
            presence.payloads.iter().any(|p| p.name() == "c"),
            "presence advertises XEP-0115 caps"
        );
    }

    #[test]
    fn available_presence_omits_show() {
        // RFC 6121 §4.7.2.1: Available is the absence of a <show>.
        let presence = build_presence_stanza(None, None, None);
        assert_eq!(presence.type_, PresenceType::None);
        assert!(presence.show.is_none());
        assert!(presence.statuses.is_empty());
        assert!(
            presence.payloads.iter().any(|p| p.name() == "c"),
            "even bare Available advertises caps"
        );
    }

    #[test]
    fn auto_away_presence_carries_xep0319_idle() {
        use crate::messaging::namespaces::NS_IDLE;
        use chrono::TimeZone;
        let since = Utc
            .with_ymd_and_hms(2024, 6, 1, 12, 0, 0)
            .single()
            .expect("valid test date");
        let presence = build_presence_stanza(None, Some(Show::Away), Some(since));
        let idle = presence
            .payloads
            .iter()
            .find(|p| p.name() == "idle" && p.ns() == NS_IDLE)
            .expect("away presence carries an <idle/> stamp");
        assert_eq!(
            idle.attr("since")
                .and_then(|s| s.parse::<DateTime<Utc>>().ok()),
            Some(since),
            "idle since is the typed last-interaction instant"
        );
        // Idle is orthogonal — caps still advertised alongside it.
        assert!(presence.payloads.iter().any(|p| p.name() == "c"));
    }

    #[test]
    fn return_from_idle_omits_idle_element() {
        use crate::messaging::namespaces::NS_IDLE;
        // XEP-0319 §back-from-idle: returning sends a normal presence with no
        // `<idle/>`. A None idle_since must not leave a stale stamp on the wire.
        let presence = build_presence_stanza(None, None, None);
        assert!(
            !presence.payloads.iter().any(|p| p.ns() == NS_IDLE),
            "return-from-idle presence has no <idle/>"
        );
    }

    #[test]
    fn parse_show_maps_rfc6121_tokens_and_rejects_others() {
        assert_eq!(parse_show("away"), Some(Show::Away));
        assert_eq!(parse_show("chat"), Some(Show::Chat));
        assert_eq!(parse_show("dnd"), Some(Show::Dnd));
        assert_eq!(parse_show("xa"), Some(Show::Xa));
        // A bogus token degrades to Available so it never reaches the wire.
        assert_eq!(parse_show("bogus"), None);
        assert_eq!(parse_show(""), None);
    }

    #[test]
    fn parses_xep0319_idle_since_from_away_presence() {
        // XEP-0319 §last-interact: an away presence carries the idle instant,
        // parsed once into a typed `DateTime<Utc>` (typed-payloads hard rule).
        // Built through the typed presence/idle builders and round-tripped
        // (no hand-written XML, so the fixture can't diverge from the wire shape).
        let since = "1969-07-21T02:56:15Z".parse::<DateTime<Utc>>().unwrap();
        let elem = Element::from(build_presence_stanza(None, Some(Show::Away), Some(since)));
        let p = parse_presence(&elem);
        assert_eq!(p.show.as_deref(), Some("away"));
        assert_eq!(p.idle_since, Some(since));
    }

    #[test]
    fn malformed_idle_since_degrades_to_none() {
        // A non-xs:dateTime `since` must not flow past the wire boundary as a
        // string — it parses to `None` (typed-payloads hard rule). The builder
        // can't emit a malformed instant, so assemble the bad `<idle/>` via the
        // typed `Element` builder rather than a raw XML string.
        let elem = Element::builder("presence", NS_CLIENT)
            .append(
                Element::builder("idle", NS_IDLE)
                    .attr(
                        minidom::rxml::xml_ncname!("since").to_owned(),
                        "not-a-timestamp",
                    )
                    .build(),
            )
            .build();
        assert!(parse_presence(&elem).idle_since.is_none());
    }

    #[test]
    fn presence_without_idle_has_no_idle_since() {
        // XEP-0319 §back-from-idle: a normal presence omits <idle/> entirely.
        let elem = Element::from(build_presence_stanza(None, Some(Show::Away), None));
        assert!(parse_presence(&elem).idle_since.is_none());
    }

    #[test]
    fn idle_in_wrong_namespace_is_not_parsed() {
        // Only `urn:xmpp:idle:1` is XEP-0319; a look-alike namespace is ignored.
        let elem = Element::builder("presence", NS_CLIENT)
            .append(
                Element::builder("idle", "urn:waddle:not-idle")
                    .attr(
                        minidom::rxml::xml_ncname!("since").to_owned(),
                        "1969-07-21T02:56:15Z",
                    )
                    .build(),
            )
            .build();
        assert!(parse_presence(&elem).idle_since.is_none());
    }

    #[test]
    fn parses_muji_active_with_content() {
        let xml = r#"<presence xmlns="jabber:client" from="room@muc.test/alice">
            <muji xmlns="urn:xmpp:jingle:muji:0">
                <content creator="initiator" name="audio">
                    <description xmlns="urn:xmpp:jingle:apps:rtp:1" media="audio"/>
                </content>
            </muji>
        </presence>"#;
        let elem: Element = xml.parse().unwrap();
        let p = parse_presence(&elem);
        let muji = p.muji.expect("muji extension parsed");
        assert!(muji.active);
        assert!(muji.audio);
        assert!(!muji.video);
        assert!(!muji.preparing);
    }

    #[test]
    fn parses_muji_video_content_media() {
        let xml = r#"<presence xmlns="jabber:client" from="room@muc.test/alice">
            <muji xmlns="urn:xmpp:jingle:muji:0">
                <content creator="initiator" name="audio">
                    <description xmlns="urn:xmpp:jingle:apps:rtp:1" media="audio"/>
                </content>
                <content creator="initiator" name="video">
                    <description xmlns="urn:xmpp:jingle:apps:rtp:1" media="video"/>
                </content>
            </muji>
        </presence>"#;
        let elem: Element = xml.parse().unwrap();
        let p = parse_presence(&elem);
        let muji = p.muji.expect("muji extension parsed");
        assert!(muji.active);
        assert!(muji.audio);
        assert!(muji.video);
    }

    #[test]
    fn parses_in_call_hand_raised_alongside_muji() {
        let xml = r#"<presence xmlns="jabber:client" from="room@muc.test/alice">
            <muji xmlns="urn:xmpp:jingle:muji:0">
                <content creator="initiator" name="audio">
                    <description xmlns="urn:xmpp:jingle:apps:rtp:1" media="audio"/>
                </content>
            </muji>
            <in-call xmlns="urn:waddle:in-call:0"><hand-raised/></in-call>
        </presence>"#;
        let elem: Element = xml.parse().unwrap();
        let p = parse_presence(&elem);
        assert!(p.muji.expect("muji parsed").active);
        assert!(p.hand_raised, "raised-hand presence state parsed");
    }

    #[test]
    fn lowered_hand_presence_has_no_in_call_child() {
        let xml = r#"<presence xmlns="jabber:client" from="room@muc.test/alice">
            <muji xmlns="urn:xmpp:jingle:muji:0">
                <content creator="initiator" name="audio">
                    <description xmlns="urn:xmpp:jingle:apps:rtp:1" media="audio"/>
                </content>
            </muji>
        </presence>"#;
        let elem: Element = xml.parse().unwrap();
        let p = parse_presence(&elem);
        assert!(!p.hand_raised, "no in-call child means hand lowered");
        assert!(!p.muted, "no in-call child means unmuted");
    }

    #[test]
    fn parses_in_call_muted_alongside_muji() {
        let xml = r#"<presence xmlns="jabber:client" from="room@muc.test/alice">
            <muji xmlns="urn:xmpp:jingle:muji:0">
                <content creator="initiator" name="audio">
                    <description xmlns="urn:xmpp:jingle:apps:rtp:1" media="audio"/>
                </content>
            </muji>
            <in-call xmlns="urn:waddle:in-call:0"><muted/></in-call>
        </presence>"#;
        let elem: Element = xml.parse().unwrap();
        let p = parse_presence(&elem);
        assert!(p.muted, "muted presence state parsed (#1030)");
        assert!(!p.hand_raised, "mute alone does not raise the hand");
    }

    #[test]
    fn parses_in_call_hand_raised_and_muted_together() {
        let xml = r#"<presence xmlns="jabber:client" from="room@muc.test/alice">
            <in-call xmlns="urn:waddle:in-call:0"><hand-raised/><muted/></in-call>
        </presence>"#;
        let elem: Element = xml.parse().unwrap();
        let p = parse_presence(&elem);
        assert!(p.hand_raised, "hand parsed when both markers present");
        assert!(p.muted, "mute parsed when both markers present");
    }

    #[test]
    fn parses_muji_media_from_rtp_description_not_content_name() {
        let xml = r#"<presence xmlns="jabber:client" from="room@muc.test/alice">
            <muji xmlns="urn:xmpp:jingle:muji:0">
                <content creator="initiator" name="video">
                    <description xmlns="urn:xmpp:jingle:apps:rtp:1" media="audio"/>
                </content>
            </muji>
        </presence>"#;
        let elem: Element = xml.parse().unwrap();
        let p = parse_presence(&elem);
        let muji = p.muji.expect("muji extension parsed");
        assert!(muji.active);
        assert!(muji.audio);
        assert!(!muji.video);
    }

    #[test]
    fn parses_muji_preparing_phase() {
        let xml = r#"<presence xmlns="jabber:client" from="room@muc.test/alice">
            <muji xmlns="urn:xmpp:jingle:muji:0"><preparing/></muji>
        </presence>"#;
        let elem: Element = xml.parse().unwrap();
        let p = parse_presence(&elem);
        let muji = p.muji.expect("preparing muji parsed");
        assert!(muji.preparing);
        assert!(
            !muji.active,
            "preparing-only muji is not yet active (XEP-0272 §Joining two-phase flow)"
        );
        assert!(!muji.audio);
        assert!(!muji.video);
    }

    #[test]
    fn missing_muji_yields_none() {
        // XEP-0272 §Leaving — the absence of the `<muji/>` element is
        // itself the leave marker; the parser surfaces this as `None`.
        let xml = r#"<presence xmlns="jabber:client" from="room@muc.test/alice"/>"#;
        let elem: Element = xml.parse().unwrap();
        let p = parse_presence(&elem);
        assert!(p.muji.is_none());
    }

    #[test]
    fn wrong_namespace_is_ignored() {
        let xml = r#"<presence xmlns="jabber:client" from="room@muc.test/alice">
            <muji xmlns="urn:waddle:not-muji"/>
        </presence>"#;
        let elem: Element = xml.parse().unwrap();
        assert!(parse_presence(&elem).muji.is_none());
    }

    #[test]
    fn parses_self_presence_status_code_110() {
        // XEP-0045 §7.2.2: the room's self-presence to the joining user
        // MUST carry `<status code='110'/>` so the client knows the
        // presence refers to itself and the roster is complete.
        let xml = r#"<presence xmlns="jabber:client" from="room@muc.test/alice">
            <x xmlns="http://jabber.org/protocol/muc#user">
                <item affiliation="member" role="participant" jid="alice@test/desktop"/>
                <status code="110"/>
            </x>
        </presence>"#;
        let elem: Element = xml.parse().unwrap();
        let p = parse_presence(&elem);
        assert!(p.muc_status.contains(&MucStatus::SelfPresence));
    }

    #[test]
    fn parses_multiple_muc_status_codes() {
        // Non-anonymous room self-presence carries both 100 and 110.
        let xml = r#"<presence xmlns="jabber:client" from="room@muc.test/alice">
            <x xmlns="http://jabber.org/protocol/muc#user">
                <item affiliation="owner" role="moderator" jid="alice@test/desktop"/>
                <status code="100"/>
                <status code="110"/>
            </x>
        </presence>"#;
        let elem: Element = xml.parse().unwrap();
        let p = parse_presence(&elem);
        assert_eq!(
            p.muc_status,
            vec![MucStatus::NonAnonymous, MucStatus::SelfPresence]
        );
    }

    #[test]
    fn presence_without_status_codes_has_empty_muc_status() {
        let xml = r#"<presence xmlns="jabber:client" from="room@muc.test/bob">
            <x xmlns="http://jabber.org/protocol/muc#user">
                <item affiliation="member" role="participant"/>
            </x>
        </presence>"#;
        let elem: Element = xml.parse().unwrap();
        assert!(parse_presence(&elem).muc_status.is_empty());
    }

    #[test]
    fn unknown_status_code_is_preserved_as_other() {
        let xml = r#"<presence xmlns="jabber:client" from="room@muc.test/alice">
            <x xmlns="http://jabber.org/protocol/muc#user">
                <item affiliation="member" role="participant"/>
                <status code="999"/>
            </x>
        </presence>"#;
        let elem: Element = xml.parse().unwrap();
        let p = parse_presence(&elem);
        assert_eq!(p.muc_status, vec![MucStatus::Other(999)]);
    }

    #[test]
    fn room_destruction_is_surfaced() {
        // XEP-0045 §10.9 Example 205: no status code, no real JID.
        let xml = r#"<presence xmlns="jabber:client" from="heath@chat.shakespeare.lit/firstwitch" type="unavailable">
            <x xmlns="http://jabber.org/protocol/muc#user">
                <item affiliation="none" role="none"/>
                <destroy jid="coven@chat.shakespeare.lit">
                    <reason>Macbeth doth come.</reason>
                </destroy>
            </x>
        </presence>"#;
        let elem: Element = xml.parse().unwrap();
        let p = parse_presence(&elem);
        assert!(p.muc_destroyed);
        assert!(p.muc_status.is_empty());
    }

    #[test]
    fn ordinary_unavailable_presence_is_not_a_destruction() {
        let xml = r#"<presence xmlns="jabber:client" from="room@muc.test/alice" type="unavailable">
            <x xmlns="http://jabber.org/protocol/muc#user">
                <item affiliation="member" role="none"/>
                <status code="110"/>
            </x>
        </presence>"#;
        let elem: Element = xml.parse().unwrap();
        assert!(!parse_presence(&elem).muc_destroyed);
    }

    #[test]
    fn status_outside_muc_user_x_is_not_collected() {
        // The top-level <status> is XEP-0045-unrelated presence status
        // text (jabber:client). Only `<status code>` children of the
        // muc#user <x> are MUC status codes.
        let xml = r#"<presence xmlns="jabber:client" from="room@muc.test/alice">
            <status>Away from keyboard</status>
            <x xmlns="http://jabber.org/protocol/muc#user">
                <item affiliation="member" role="participant"/>
                <status code="110"/>
            </x>
        </presence>"#;
        let elem: Element = xml.parse().unwrap();
        let p = parse_presence(&elem);
        assert_eq!(p.muc_status, vec![MucStatus::SelfPresence]);
        assert_eq!(p.status.as_deref(), Some("Away from keyboard"));
    }
}
