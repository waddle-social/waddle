//! XEP-0430 Inbox conformance tests over the WebSocket transport.
//!
//! These tests pin the standards-track wire shape Waddle now serves
//! under `urn:xmpp:inbox:1`:
//!
//! 1. Empty inbox: a single `<iq type='result'><fin total='0'/></iq>`
//!    with no streamed entry messages.
//! 2. Populated inbox: one `<message><entry/></message>` per
//!    conversation followed by the `<fin/>` IQ; `total` matches the
//!    streamed entry count.
//! 3. `unread-only='true'` filters out conversations with unread=0.
//! 4. `messages='false'` elides the embedded MAM `<result/>` payload
//!    and emits only the bare `<entry/>` element.
//! 5. RSM `<max/>` pages the response and the `<fin/>` carries an RSM
//!    `<set/>` with `first`/`last`/`count`.
//! 6. A XEP-0333 `displayed` or `acknowledged` chat marker, in a room or a
//!    one-to-one chat, reads the marked message and the ones before it and
//!    leaves later messages unread; markers for unknown messages or older
//!    than the read position are ignored. Reflected in the next inbox query.
//!    The inbox is advertised in disco#info.
//! 7. A personal mention (XEP-0372 reference) in an open room gives a
//!    never-joined, offline non-member an inbox row with `unread='1'`;
//!    members-only rooms, permission-graph bans, blocked senders, the
//!    XEP-0513 §304 mention cap, corrections, and self-mentions do not.

use waddle_ws_test_support as ws_common;

use std::str::FromStr;
use tokio::sync::Mutex;
use ws_common::{TestServer, WsXmppClient};
use xmpp_parsers::minidom::Element;

const DOMAIN: &str = "localhost";
const PRIMARY_USER: &str = "admin";
const PEER_USER: &str = "peer";
const PEER_PASSWORD: &str = "peer-password-1";
const CLIENT_NS: &str = "jabber:client";
const NS_INBOX: &str = "urn:xmpp:inbox:1";
const NS_MAM: &str = "urn:xmpp:mam:2";
const NS_FORWARD: &str = "urn:xmpp:forward:0";
const NS_RSM: &str = "http://jabber.org/protocol/rsm";
const NS_CHAT_MARKERS: &str = "urn:xmpp:chat-markers:0";

static TEST_SERIAL: Mutex<()> = Mutex::const_new(());

async fn primary_client(server: &TestServer, resource: &str) -> WsXmppClient {
    let password = server.fixed_account_password().to_string();
    WsXmppClient::connect_and_auth(&server.ws_url(), DOMAIN, PRIMARY_USER, &password, resource)
        .await
        .expect("connect primary")
}

async fn peer_client(server: &TestServer, resource: &str) -> WsXmppClient {
    WsXmppClient::connect_and_auth(&server.ws_url(), DOMAIN, PEER_USER, PEER_PASSWORD, resource)
        .await
        .expect("connect peer")
}

fn element_to_xml(element: Element) -> String {
    let mut buf = Vec::new();
    element.write_to(&mut buf).expect("serialize XML");
    String::from_utf8(buf).expect("UTF-8")
}

/// Build a XEP-0430 inbox query IQ. All knobs are explicit so the test
/// table reads as the request wire-shape it pins.
fn inbox_query_iq(
    id: &str,
    unread_only: Option<bool>,
    messages: Option<bool>,
    rsm_max: Option<u32>,
) -> String {
    let mut inbox = Element::builder("inbox", NS_INBOX).build();
    if let Some(value) = unread_only {
        inbox.set_attr(
            minidom::rxml::Namespace::NONE,
            minidom::rxml::xml_ncname!("unread-only").to_owned(),
            if value { "true" } else { "false" },
        );
    }
    if let Some(value) = messages {
        inbox.set_attr(
            minidom::rxml::Namespace::NONE,
            minidom::rxml::xml_ncname!("messages").to_owned(),
            if value { "true" } else { "false" },
        );
    }
    if let Some(max) = rsm_max {
        let mut set = Element::builder("set", NS_RSM).build();
        let mut max_el = Element::builder("max", NS_RSM).build();
        max_el.append_text_node(max.to_string());
        set.append_child(max_el);
        inbox.append_child(set);
    }
    let iq = Element::builder("iq", CLIENT_NS)
        .attr(minidom::rxml::xml_ncname!("type").to_owned(), "get")
        .attr(minidom::rxml::xml_ncname!("id").to_owned(), id)
        .append(inbox)
        .build();
    element_to_xml(iq)
}

/// Read every frame from the inbox query response. The stream
/// terminates with the `<iq type='result'>` containing `<fin/>`. We
/// filter frames by the IQ id, by `queryid='<id>'` on embedded MAM
/// results, or by the query response's direct official `<entry/>`.
/// Unsolicited push headlines use the private `<push/>` wrapper, so
/// direct non-headline entries are safe to keep here.
async fn collect_inbox_response(client: &mut WsXmppClient, id: &str) -> Vec<String> {
    let queryid_marker = format!("queryid='{id}'");
    let mut frames = Vec::new();
    loop {
        let frame = client
            .recv_matching(|candidate| {
                let matches_fin = candidate.contains("<iq") && candidate.contains(id);
                let matches_entry = (candidate.contains("<message")
                    && candidate.contains(queryid_marker.as_str()))
                    || is_inbox_query_entry_frame(candidate);
                matches_fin || matches_entry
            })
            .await
            .expect("inbox response frame");
        let is_fin_iq = frame.contains("<iq") && frame.contains(id) && frame.contains("<fin");
        frames.push(frame);
        if is_fin_iq {
            return frames;
        }
    }
}

fn is_inbox_query_entry_frame(candidate: &str) -> bool {
    let Ok(element) = Element::from_str(candidate) else {
        return false;
    };
    element.name() == "message"
        && element.attr("type") != Some("headline")
        && element
            .children()
            .any(|child| child.name() == "entry" && child.ns() == NS_INBOX)
}

fn parse_fin(xml: &str) -> Element {
    let element = Element::from_str(xml).expect("valid fin IQ XML");
    assert_eq!(element.name(), "iq");
    assert_eq!(
        element.attr("type"),
        Some("result"),
        "fin must be a result IQ: {xml}"
    );
    element
        .children()
        .find(|c| c.name() == "fin" && c.ns() == NS_INBOX)
        .cloned()
        .unwrap_or_else(|| panic!("no <fin xmlns='{NS_INBOX}'/> in {xml}"))
}

fn entries_from_response(frames: &[String]) -> Vec<Element> {
    frames
        .iter()
        .filter_map(|frame| Element::from_str(frame).ok())
        .filter(|el| el.name() == "message")
        .filter_map(|message| {
            message
                .children()
                .find(|c| c.name() == "entry" && c.ns() == NS_INBOX)
                .cloned()
        })
        .collect()
}

fn mam_results_from_response(frames: &[String]) -> Vec<Element> {
    frames
        .iter()
        .filter_map(|frame| Element::from_str(frame).ok())
        .filter(|el| el.name() == "message")
        .filter_map(|message| {
            message
                .children()
                .find(|c| c.name() == "result" && c.ns() == NS_MAM)
                .cloned()
        })
        .collect()
}

/// Send a DM and wait for the recipient's delivered frame so the
/// inbox projection has surely run.
async fn send_dm(
    sender: &mut WsXmppClient,
    recipient: &mut WsXmppClient,
    recipient_bare: &str,
    msg_id: &str,
    body: &str,
) {
    sender
        .send(&format!(
            r#"<message xmlns='{CLIENT_NS}' type='chat' to='{recipient_bare}' id='{msg_id}'><body>{body}</body></message>"#
        ))
        .await
        .expect("send dm");
    recipient
        .recv_matching(|frame| frame.contains(msg_id))
        .await
        .expect("dm delivered");
}

#[tokio::test]
async fn empty_inbox_returns_fin_only() {
    let _guard = TEST_SERIAL.lock().await;
    let server = TestServer::start_with_extra_accounts(&[(PEER_USER, PEER_PASSWORD)]);
    let mut client = primary_client(&server, "ib-empty").await;

    client
        .send(&inbox_query_iq("ib-empty-1", None, None, None))
        .await
        .expect("send inbox query");
    let frames = collect_inbox_response(&mut client, "ib-empty-1").await;
    assert_eq!(
        entries_from_response(&frames).len(),
        0,
        "empty inbox emits no streamed entry messages: {frames:?}"
    );
    let fin = parse_fin(frames.last().expect("at least the fin IQ"));
    assert_eq!(fin.attr("total"), Some("0"), "empty fin total: {fin:?}");
    assert_eq!(fin.attr("unread"), Some("0"), "empty fin unread: {fin:?}");

    let _ = client.close().await;
}

#[tokio::test]
async fn populated_inbox_streams_entry_per_conversation() {
    let _guard = TEST_SERIAL.lock().await;
    let server = TestServer::start_with_extra_accounts(&[(PEER_USER, PEER_PASSWORD)]);
    let mut primary = primary_client(&server, "ib-pop").await;
    let mut peer = peer_client(&server, "ib-pop-peer").await;

    let primary_bare = format!("{PRIMARY_USER}@{DOMAIN}");
    send_dm(&mut peer, &mut primary, &primary_bare, "msg-pop-1", "hi 1").await;
    send_dm(&mut peer, &mut primary, &primary_bare, "msg-pop-2", "hi 2").await;
    // Give the inbox projection a beat to settle.
    tokio::time::sleep(std::time::Duration::from_millis(150)).await;

    primary
        .send(&inbox_query_iq("ib-pop-1", None, None, None))
        .await
        .expect("send inbox query");
    let frames = collect_inbox_response(&mut primary, "ib-pop-1").await;
    let entries = entries_from_response(&frames);
    assert_eq!(
        entries.len(),
        1,
        "two DMs from the same peer collapse into one inbox row: {frames:?}"
    );
    let peer_bare = format!("{PEER_USER}@{DOMAIN}");
    assert_eq!(entries[0].attr("jid"), Some(peer_bare.as_str()));
    assert_eq!(
        entries[0].attr("unread"),
        Some("2"),
        "two unread messages: {entries:?}"
    );

    let fin = parse_fin(frames.last().expect("fin"));
    assert_eq!(fin.attr("total"), Some("1"));
    assert_eq!(fin.attr("unread"), Some("1"));

    // `messages='true'` default: the streamed message must carry a
    // MAM `<result/>` with the forwarded body of the latest DM.
    let results = mam_results_from_response(&frames);
    assert_eq!(results.len(), 1, "messages=true embeds one MAM result");
    let forwarded = results[0]
        .children()
        .find(|c| c.name() == "forwarded" && c.ns() == NS_FORWARD)
        .expect("forwarded element");
    let inner = forwarded
        .children()
        .find(|c| c.name() == "message")
        .expect("forwarded inner message");
    let body = inner
        .children()
        .find(|c| c.name() == "body")
        .map(|el| el.text())
        .unwrap_or_default();
    assert_eq!(
        body, "hi 2",
        "latest DM body in forwarded result: {inner:?}"
    );

    let _ = primary.close().await;
    let _ = peer.close().await;
}

/// A message body longer than the XML parser's 8192-byte token limit must
/// not reach the inbox row's `preview` attribute whole: the response would
/// be unparseable, which used to take the server down.
#[tokio::test]
async fn long_message_body_yields_a_bounded_preview() {
    let _guard = TEST_SERIAL.lock().await;
    let server = TestServer::start_with_extra_accounts(&[(PEER_USER, PEER_PASSWORD)]);
    let mut primary = primary_client(&server, "ib-long").await;
    let mut peer = peer_client(&server, "ib-long-peer").await;

    let primary_bare = format!("{PRIMARY_USER}@{DOMAIN}");
    let body = "long message ".repeat(700);
    send_dm(&mut peer, &mut primary, &primary_bare, "msg-long-1", &body).await;
    tokio::time::sleep(std::time::Duration::from_millis(150)).await;

    primary
        .send(&inbox_query_iq("ib-long-1", None, None, None))
        .await
        .expect("send inbox query");
    let frames = collect_inbox_response(&mut primary, "ib-long-1").await;
    assert_eq!(entries_from_response(&frames).len(), 1, "{frames:?}");

    let preview = frames
        .iter()
        .filter_map(|frame| Element::from_str(frame).ok())
        .find_map(|message| {
            message
                .children()
                .find(|c| c.name() == "metadata")
                .and_then(|metadata| metadata.attr("preview").map(ToOwned::to_owned))
        })
        .expect("metadata carries a preview");
    assert_eq!(
        preview.chars().count(),
        256,
        "preview is bounded: {preview}"
    );
    assert!(body.starts_with(preview.trim_end_matches('…')));

    let _ = primary.close().await;
    let _ = peer.close().await;
}

#[tokio::test]
async fn unread_only_filters_zero_unread_rows() {
    let _guard = TEST_SERIAL.lock().await;
    let server = TestServer::start_with_extra_accounts(&[(PEER_USER, PEER_PASSWORD)]);
    let mut primary = primary_client(&server, "ib-uo").await;
    let mut peer = peer_client(&server, "ib-uo-peer").await;

    let primary_bare = format!("{PRIMARY_USER}@{DOMAIN}");
    let peer_bare = format!("{PEER_USER}@{DOMAIN}");
    send_dm(
        &mut peer,
        &mut primary,
        &primary_bare,
        "msg-uo-1",
        "hi unread",
    )
    .await;
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;

    // Mark-read clears unread for the peer DM.
    primary
        .send(&format!(
            r#"<iq xmlns='{CLIENT_NS}' type='set' to='{primary_bare}' id='ib-uo-mark'>
                <mark-read xmlns='urn:waddle:inbox:0' partner='{peer_bare}'/>
            </iq>"#
        ))
        .await
        .expect("send mark-read");
    primary
        .recv_matching(|frame| frame.contains("ib-uo-mark"))
        .await
        .expect("mark-read result");

    primary
        .send(&inbox_query_iq("ib-uo-q", Some(true), None, None))
        .await
        .expect("send unread-only query");
    let frames = collect_inbox_response(&mut primary, "ib-uo-q").await;
    assert!(
        entries_from_response(&frames).is_empty(),
        "unread-only must hide cleared conversations: {frames:?}"
    );
    let fin = parse_fin(frames.last().expect("fin"));
    // XEP-0430 §Querying: `total` counts conversations within the inbox,
    // not the filtered listing; the cleared conversation still counts.
    assert_eq!(
        fin.attr("total"),
        Some("1"),
        "unread-only must not shrink the inbox-wide total"
    );
    assert_eq!(fin.attr("unread"), Some("0"));
    assert_eq!(fin.attr("all-unread"), Some("0"));

    let _ = primary.close().await;
    let _ = peer.close().await;
}

#[tokio::test]
async fn messages_false_elides_mam_result_payload() {
    let _guard = TEST_SERIAL.lock().await;
    let server = TestServer::start_with_extra_accounts(&[(PEER_USER, PEER_PASSWORD)]);
    let mut primary = primary_client(&server, "ib-nm").await;
    let mut peer = peer_client(&server, "ib-nm-peer").await;

    let primary_bare = format!("{PRIMARY_USER}@{DOMAIN}");
    send_dm(
        &mut peer,
        &mut primary,
        &primary_bare,
        "msg-nm-1",
        "bodyless",
    )
    .await;
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;

    primary
        .send(&inbox_query_iq("ib-nm-q", None, Some(false), None))
        .await
        .expect("send messages=false query");
    let frames = collect_inbox_response(&mut primary, "ib-nm-q").await;
    let entries = entries_from_response(&frames);
    assert_eq!(entries.len(), 1, "still emits the entry: {frames:?}");
    let results = mam_results_from_response(&frames);
    assert!(
        results.is_empty(),
        "messages=false must elide all MAM <result/> payloads: {frames:?}"
    );

    let _ = primary.close().await;
    let _ = peer.close().await;
}

#[tokio::test]
async fn rsm_max_pages_response_and_fin_carries_cursor() {
    let _guard = TEST_SERIAL.lock().await;
    let server = TestServer::start_with_extra_accounts(&[
        (PEER_USER, PEER_PASSWORD),
        ("peer2", "peer2-password"),
        ("peer3", "peer3-password"),
    ]);
    let mut primary = primary_client(&server, "ib-rsm").await;
    let mut peer1 = peer_client(&server, "ib-rsm-p1").await;
    let mut peer2 = WsXmppClient::connect_and_auth(
        &server.ws_url(),
        DOMAIN,
        "peer2",
        "peer2-password",
        "ib-rsm-p2",
    )
    .await
    .expect("connect peer2");
    let mut peer3 = WsXmppClient::connect_and_auth(
        &server.ws_url(),
        DOMAIN,
        "peer3",
        "peer3-password",
        "ib-rsm-p3",
    )
    .await
    .expect("connect peer3");

    let primary_bare = format!("{PRIMARY_USER}@{DOMAIN}");
    send_dm(&mut peer1, &mut primary, &primary_bare, "rsm-1", "one").await;
    send_dm(&mut peer2, &mut primary, &primary_bare, "rsm-2", "two").await;
    send_dm(&mut peer3, &mut primary, &primary_bare, "rsm-3", "three").await;
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;

    primary
        .send(&inbox_query_iq("ib-rsm-q", None, Some(false), Some(2)))
        .await
        .expect("send paged query");
    let frames = collect_inbox_response(&mut primary, "ib-rsm-q").await;
    let entries = entries_from_response(&frames);
    assert_eq!(entries.len(), 2, "max=2 returns 2 entries: {frames:?}");
    let fin = parse_fin(frames.last().expect("fin"));
    assert_eq!(
        fin.attr("total"),
        Some("3"),
        "total is inbox-wide, not the page size"
    );
    let set = fin
        .children()
        .find(|c| c.name() == "set" && c.ns() == NS_RSM)
        .expect("fin carries RSM set when client asked for paging");
    assert!(
        set.children()
            .any(|c| c.name() == "count" && c.ns() == NS_RSM),
        "RSM set has <count/>: {fin:?}"
    );

    let _ = primary.close().await;
    let _ = peer1.close().await;
    let _ = peer2.close().await;
    let _ = peer3.close().await;
}

#[tokio::test]
async fn fin_counts_are_inbox_wide_regardless_of_page() {
    let _guard = TEST_SERIAL.lock().await;
    let server = TestServer::start_with_extra_accounts(&[
        (PEER_USER, PEER_PASSWORD),
        ("peer2", "peer2-password"),
        ("peer3", "peer3-password"),
    ]);
    let mut primary = primary_client(&server, "ib-cnt").await;
    let mut peer1 = peer_client(&server, "ib-cnt-p1").await;
    let mut peer2 = WsXmppClient::connect_and_auth(
        &server.ws_url(),
        DOMAIN,
        "peer2",
        "peer2-password",
        "ib-cnt-p2",
    )
    .await
    .expect("connect peer2");
    let mut peer3 = WsXmppClient::connect_and_auth(
        &server.ws_url(),
        DOMAIN,
        "peer3",
        "peer3-password",
        "ib-cnt-p3",
    )
    .await
    .expect("connect peer3");

    // peer1: 2 unread, peer2: 1 unread, peer3: 1 unread then cleared.
    let primary_bare = format!("{PRIMARY_USER}@{DOMAIN}");
    send_dm(&mut peer1, &mut primary, &primary_bare, "cnt-1a", "a").await;
    send_dm(&mut peer1, &mut primary, &primary_bare, "cnt-1b", "b").await;
    send_dm(&mut peer2, &mut primary, &primary_bare, "cnt-2a", "c").await;
    send_dm(&mut peer3, &mut primary, &primary_bare, "cnt-3a", "d").await;
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    primary
        .send(&format!(
            r#"<iq xmlns='{CLIENT_NS}' type='set' to='{primary_bare}' id='ib-cnt-mark'>
                <mark-read xmlns='urn:waddle:inbox:0' partner='peer3@{DOMAIN}'/>
            </iq>"#
        ))
        .await
        .expect("send mark-read");
    primary
        .recv_matching(|frame| frame.contains("ib-cnt-mark"))
        .await
        .expect("mark-read result");

    // Unfiltered full listing, a page of 1, and an unread-only page of 1
    // must all report the same inbox-wide counts: 3 conversations,
    // 2 with unread messages, 3 unread messages.
    let queries = [
        ("ib-cnt-all", None, None, 3usize),
        ("ib-cnt-p1", None, Some(1), 1),
        ("ib-cnt-uo", Some(true), Some(1), 1),
    ];
    for (id, unread_only, max, expected_entries) in queries {
        primary
            .send(&inbox_query_iq(id, unread_only, Some(false), max))
            .await
            .expect("send query");
        let frames = collect_inbox_response(&mut primary, id).await;
        assert_eq!(
            entries_from_response(&frames).len(),
            expected_entries,
            "{id}: {frames:?}"
        );
        let fin = parse_fin(frames.last().expect("fin"));
        assert_eq!(fin.attr("total"), Some("3"), "{id}: total");
        assert_eq!(fin.attr("unread"), Some("2"), "{id}: unread");
        assert_eq!(fin.attr("all-unread"), Some("3"), "{id}: all-unread");
    }

    let _ = primary.close().await;
    let _ = peer1.close().await;
    let _ = peer2.close().await;
    let _ = peer3.close().await;
}

#[tokio::test]
async fn xep0333_displayed_marker_decrements_unread() {
    let _guard = TEST_SERIAL.lock().await;
    let server = TestServer::start_with_extra_accounts(&[(PEER_USER, PEER_PASSWORD)]);
    let mut primary = primary_client(&server, "ib-mk").await;
    let mut peer = peer_client(&server, "ib-mk-peer").await;

    // Use a MUC room so the XEP-0333 → MAM → mark_read bridge fires.
    let room = format!("inbox-mk-{}@muc.{DOMAIN}", uuid::Uuid::new_v4());
    primary
        .send(&format!(
            r#"<presence to='{room}/{PRIMARY_USER}'><x xmlns='http://jabber.org/protocol/muc'/></presence>"#
        ))
        .await
        .expect("join muc");
    primary
        .recv_until(|frame| frame.contains("<subject"))
        .await
        .expect("muc joined");

    let msg_id = "mk-msg-1";
    primary
        .send(&format!(
            r#"<message type='groupchat' to='{room}' id='{msg_id}'><body>seen me</body></message>"#
        ))
        .await
        .expect("send groupchat");
    primary
        .recv_matching(|frame| frame.contains(msg_id))
        .await
        .expect("groupchat echo");

    // Peer joins later so the MUC has another occupant for the displayed
    // bridge to act on; not strictly required but mirrors the production
    // shape.
    peer.send(&format!(
        r#"<presence to='{room}/{PEER_USER}'><x xmlns='http://jabber.org/protocol/muc'/></presence>"#
    ))
    .await
    .expect("peer join");

    // Send the XEP-0333 displayed marker from the primary user so the
    // server's interpreter arm runs `mark_inbox_read_from_displayed`.
    primary
        .send(&format!(
            r#"<message type='groupchat' to='{room}'>
                <displayed xmlns='{NS_CHAT_MARKERS}' id='{msg_id}'/>
            </message>"#
        ))
        .await
        .expect("send displayed marker");
    tokio::time::sleep(std::time::Duration::from_millis(250)).await;

    primary
        .send(&inbox_query_iq("ib-mk-q", None, Some(false), None))
        .await
        .expect("send inbox query");
    let frames = collect_inbox_response(&mut primary, "ib-mk-q").await;
    let fin = parse_fin(frames.last().expect("fin"));
    assert_eq!(
        fin.attr("unread"),
        Some("0"),
        "displayed marker should clear unread before the next query: {fin:?}"
    );

    let _ = primary.close().await;
    let _ = peer.close().await;
}

// ---------------------------------------------------------------------------
// Mentioned non-members (XEP-0372 / XEP-0513 personal mentions)
// ---------------------------------------------------------------------------

const NS_MUC: &str = "http://jabber.org/protocol/muc";
const NS_COMMANDS: &str = "http://jabber.org/protocol/commands";
const NS_DATA: &str = "jabber:x:data";
const NS_REFERENCE: &str = "urn:xmpp:reference:0";
const NS_CORRECT: &str = "urn:xmpp:message-correct:0";
const NS_BLOCKING: &str = "urn:xmpp:blocking";
const NODE_CHANNELS_CREATE: &str = "urn:waddle:admin:channels:create:0";
const NODE_CHANNELS_SET_AFFILIATION: &str = "urn:waddle:admin:channels:set-affiliation:0";
const OTHER_USER: &str = "carol";
const OTHER_PASSWORD: &str = "carol-password-1";

fn mention_server() -> TestServer {
    TestServer::start_with_extra_accounts(&[
        (PEER_USER, PEER_PASSWORD),
        (OTHER_USER, OTHER_PASSWORD),
    ])
}

fn bare_of(user: &str) -> String {
    format!("{user}@{DOMAIN}")
}

fn data_field(var: &str, value: &str) -> Element {
    Element::builder("field", NS_DATA)
        .attr(minidom::rxml::xml_ncname!("var").to_owned(), var)
        .append(
            Element::builder("value", NS_DATA)
                .append(value.to_string())
                .build(),
        )
        .build()
}

/// Run one admin V2 ad-hoc command and return its response frame.
async fn admin_command(
    client: &mut WsXmppClient,
    node: &str,
    id: &str,
    fields: &[(&str, &str)],
) -> String {
    let mut form = Element::builder("x", NS_DATA)
        .attr(minidom::rxml::xml_ncname!("type").to_owned(), "submit")
        .append(data_field("FORM_TYPE", node))
        .build();
    for (var, value) in fields {
        form.append_child(data_field(var, value));
    }
    let command = Element::builder("command", NS_COMMANDS)
        .attr(minidom::rxml::xml_ncname!("node").to_owned(), node)
        .attr(minidom::rxml::xml_ncname!("action").to_owned(), "execute")
        .append(form)
        .build();
    let iq = Element::builder("iq", CLIENT_NS)
        .attr(minidom::rxml::xml_ncname!("type").to_owned(), "set")
        .attr(minidom::rxml::xml_ncname!("id").to_owned(), id)
        .attr(minidom::rxml::xml_ncname!("to").to_owned(), DOMAIN)
        .append(command)
        .build();
    client
        .send(&element_to_xml(iq))
        .await
        .expect("send command");
    let id_dq = format!(r#"id="{id}""#);
    let id_sq = format!("id='{id}'");
    let response = client
        .recv_matching(|frame| {
            frame.contains("<iq") && (frame.contains(&id_dq) || frame.contains(&id_sq))
        })
        .await
        .expect("command response");
    assert!(
        response.contains("type='result'") || response.contains(r#"type="result""#),
        "admin command {node} failed: {response}"
    );
    response
}

fn find_field_value(element: &Element, var: &str) -> Option<String> {
    if element.name() == "field" && element.attr("var") == Some(var) {
        return element
            .children()
            .find(|child| child.name() == "value")
            .map(Element::text);
    }
    element
        .children()
        .find_map(|child| find_field_value(child, var))
}

/// Create a managed channel (admin is its owner) and return its room JID.
async fn create_channel(client: &mut WsXmppClient, name: &str, members_only: bool) -> String {
    let response = admin_command(
        client,
        NODE_CHANNELS_CREATE,
        &format!("create-{name}"),
        &[
            ("name", name),
            ("members_only", if members_only { "1" } else { "0" }),
        ],
    )
    .await;
    let element = Element::from_str(&response).expect("command response XML");
    find_field_value(&element, "channel_jid").expect("channel_jid in create response")
}

async fn join_as(client: &mut WsXmppClient, room: &str, nick: &str) {
    let presence = Element::builder("presence", CLIENT_NS)
        .attr(
            minidom::rxml::xml_ncname!("to").to_owned(),
            format!("{room}/{nick}"),
        )
        .append(Element::builder("x", NS_MUC).build())
        .build();
    client
        .send(&element_to_xml(presence))
        .await
        .expect("send join");
    client
        .recv_until(|frame| frame.contains("<subject"))
        .await
        .expect("room joined");
}

/// A groupchat message that personally mentions `mentioned` by XEP-0372
/// reference, optionally as an XEP-0308 correction of `replaces`.
fn groupchat_xml(
    room: &str,
    id: &str,
    body: &str,
    mentioned: &[String],
    replaces: Option<&str>,
) -> String {
    let mut message = Element::builder("message", CLIENT_NS)
        .attr(minidom::rxml::xml_ncname!("type").to_owned(), "groupchat")
        .attr(minidom::rxml::xml_ncname!("to").to_owned(), room)
        .attr(minidom::rxml::xml_ncname!("id").to_owned(), id)
        .append(
            Element::builder("body", CLIENT_NS)
                .append(body.to_string())
                .build(),
        )
        .build();
    for jid in mentioned {
        message.append_child(
            Element::builder("reference", NS_REFERENCE)
                .attr(minidom::rxml::xml_ncname!("type").to_owned(), "mention")
                .attr(
                    minidom::rxml::xml_ncname!("uri").to_owned(),
                    format!("xmpp:{jid}"),
                )
                .build(),
        );
    }
    if let Some(original) = replaces {
        message.append_child(
            Element::builder("replace", NS_CORRECT)
                .attr(minidom::rxml::xml_ncname!("id").to_owned(), original)
                .build(),
        );
    }
    element_to_xml(message)
}

async fn send_groupchat(client: &mut WsXmppClient, xml: String, id: &str) -> String {
    client.send(&xml).await.expect("send groupchat");
    let marker_sq = format!("id='{id}'");
    let marker_dq = format!(r#"id="{id}""#);
    let reflection = client
        .recv_matching(|frame| {
            frame.contains("<message") && (frame.contains(&marker_sq) || frame.contains(&marker_dq))
        })
        .await
        .expect("groupchat reflection");
    assert!(
        !reflection.contains("type='error'") && !reflection.contains(r#"type="error""#),
        "groupchat {id} was rejected: {reflection}"
    );
    reflection
}

/// The caller's inbox entry for `room` plus the body of its latest
/// message, from one XEP-0430 query.
async fn room_row(client: &mut WsXmppClient, room: &str, id: &str) -> Option<(Element, String)> {
    client
        .send(&inbox_query_iq(id, None, None, None))
        .await
        .expect("send inbox query");
    let frames = collect_inbox_response(client, id).await;
    frames
        .iter()
        .filter_map(|frame| Element::from_str(frame).ok())
        .filter(|message| message.name() == "message")
        .find_map(|message| {
            let entry = message
                .children()
                .find(|child| child.name() == "entry" && child.ns() == NS_INBOX)?;
            if entry.attr("jid") != Some(room) {
                return None;
            }
            let body = message
                .children()
                .find(|child| child.name() == "result" && child.ns() == NS_MAM)
                .and_then(|result| {
                    result
                        .children()
                        .find(|child| child.name() == "forwarded" && child.ns() == NS_FORWARD)
                })
                .and_then(|forwarded| forwarded.children().find(|child| child.name() == "message"))
                .and_then(|inner| inner.children().find(|child| child.name() == "body"))
                .map(Element::text)
                .unwrap_or_default();
            Some((entry.clone(), body))
        })
}

/// Poll the caller's inbox until its row for `room` shows `body` as the
/// latest message. Room dispatch is serialized, so once the sender's own
/// row reflects a later message every earlier message's projection has
/// completed.
async fn wait_for_room_body(client: &mut WsXmppClient, room: &str, body: &str) -> Element {
    for attempt in 0..50 {
        if let Some((entry, latest)) = room_row(client, room, &format!("wait-{attempt}")).await {
            if latest == body {
                return entry;
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    panic!("inbox row for {room} never showed {body:?}");
}

/// Send a plain barrier message and wait for the sender's own row to show
/// it, proving every earlier message in `room` has been projected.
async fn barrier(admin: &mut WsXmppClient, room: &str) {
    let body = format!("barrier-{}", uuid::Uuid::new_v4());
    let _ = send_groupchat(admin, groupchat_xml(room, &body, &body, &[], None), &body).await;
    wait_for_room_body(admin, room, &body).await;
}

async fn user_room_row(
    server: &TestServer,
    user: &str,
    password: &str,
    room: &str,
) -> Option<Element> {
    let mut client = WsXmppClient::connect_and_auth(
        &server.ws_url(),
        DOMAIN,
        user,
        password,
        &format!("mention-check-{}", uuid::Uuid::new_v4()),
    )
    .await
    .expect("connect mention check client");
    let row = room_row(&mut client, room, "mention-check")
        .await
        .map(|(entry, _)| entry);
    let _ = client.close().await;
    row
}

#[tokio::test]
async fn xep0430_mention_gives_offline_non_member_an_inbox_row() {
    let _guard = TEST_SERIAL.lock().await;
    let server = mention_server();
    let mut admin = primary_client(&server, "mention-open").await;
    let room = create_channel(&mut admin, "mention-open", false).await;
    join_as(&mut admin, &room, PRIMARY_USER).await;

    // The peer has never joined and is offline. The same message also
    // names the sender (self-mention), an account that does not exist,
    // and a JID on another domain; none of those may block the peer's row.
    let _ = send_groupchat(
        &mut admin,
        groupchat_xml(
            &room,
            "mention-open-1",
            "hey @peer",
            &[
                bare_of(PEER_USER),
                bare_of(PRIMARY_USER),
                bare_of("ghost"),
                "someone@elsewhere.example".to_string(),
            ],
            None,
        ),
        "mention-open-1",
    )
    .await;
    let sender_row = wait_for_room_body(&mut admin, &room, "hey @peer").await;
    assert_eq!(
        sender_row.attr("unread"),
        Some("0"),
        "a self-mention never bumps the sender's own unread: {sender_row:?}"
    );

    let mut peer = peer_client(&server, "mention-open-peer").await;
    let peer_row = wait_for_room_body(&mut peer, &room, "hey @peer").await;
    assert_eq!(
        peer_row.attr("unread"),
        Some("1"),
        "the mentioned offline non-member gets one unread: {peer_row:?}"
    );

    let _ = peer.close().await;
    let _ = admin.close().await;
}

#[tokio::test]
async fn xep0430_mention_does_not_reach_non_member_of_members_only_room() {
    let _guard = TEST_SERIAL.lock().await;
    let server = mention_server();
    let mut admin = primary_client(&server, "mention-private").await;
    let room = create_channel(&mut admin, "mention-private", true).await;
    // A members-only room admits only affiliated users, so make the
    // sender a member before joining.
    admin_command(
        &mut admin,
        NODE_CHANNELS_SET_AFFILIATION,
        "member-admin",
        &[
            ("channel_jid", room.as_str()),
            ("member_jid", bare_of(PRIMARY_USER).as_str()),
            ("affiliation", "member"),
        ],
    )
    .await;
    join_as(&mut admin, &room, PRIMARY_USER).await;

    let _ = send_groupchat(
        &mut admin,
        groupchat_xml(
            &room,
            "mention-private-1",
            "hey @peer",
            &[bare_of(PEER_USER)],
            None,
        ),
        "mention-private-1",
    )
    .await;
    barrier(&mut admin, &room).await;

    assert!(
        user_room_row(&server, PEER_USER, PEER_PASSWORD, &room)
            .await
            .is_none(),
        "a members-only room must not project a row for a mentioned non-member"
    );
    let _ = admin.close().await;
}

#[tokio::test]
async fn xep0430_mention_does_not_reach_permission_graph_banned_user() {
    let _guard = TEST_SERIAL.lock().await;
    let server = mention_server();
    let mut admin = primary_client(&server, "mention-banned").await;
    let room = create_channel(&mut admin, "mention-banned", false).await;
    admin_command(
        &mut admin,
        NODE_CHANNELS_SET_AFFILIATION,
        "ban-carol",
        &[
            ("channel_jid", room.as_str()),
            ("member_jid", bare_of(OTHER_USER).as_str()),
            ("affiliation", "outcast"),
        ],
    )
    .await;
    join_as(&mut admin, &room, PRIMARY_USER).await;

    let _ = send_groupchat(
        &mut admin,
        groupchat_xml(
            &room,
            "mention-banned-1",
            "hey @carol @peer",
            &[bare_of(OTHER_USER), bare_of(PEER_USER)],
            None,
        ),
        "mention-banned-1",
    )
    .await;
    barrier(&mut admin, &room).await;

    assert!(
        user_room_row(&server, OTHER_USER, OTHER_PASSWORD, &room)
            .await
            .is_none(),
        "an outcast may not enter the room, so a mention gives them no row"
    );
    assert!(
        user_room_row(&server, PEER_USER, PEER_PASSWORD, &room)
            .await
            .is_some(),
        "the other mentioned non-member in the same message still gets a row"
    );
    let _ = admin.close().await;
}

#[tokio::test]
async fn xep0430_mention_does_not_reach_user_who_blocked_the_sender() {
    let _guard = TEST_SERIAL.lock().await;
    let server = mention_server();
    let mut peer = peer_client(&server, "mention-blocker").await;
    let block = Element::builder("iq", CLIENT_NS)
        .attr(minidom::rxml::xml_ncname!("type").to_owned(), "set")
        .attr(minidom::rxml::xml_ncname!("id").to_owned(), "block-admin")
        .append(
            Element::builder("block", NS_BLOCKING)
                .append(
                    Element::builder("item", NS_BLOCKING)
                        .attr(
                            minidom::rxml::xml_ncname!("jid").to_owned(),
                            bare_of(PRIMARY_USER),
                        )
                        .build(),
                )
                .build(),
        )
        .build();
    peer.send(&element_to_xml(block)).await.expect("send block");
    peer.recv_matching(|frame| frame.contains("block-admin") && frame.contains("result"))
        .await
        .expect("block result");
    let _ = peer.close().await;

    let mut admin = primary_client(&server, "mention-blocked").await;
    let room = create_channel(&mut admin, "mention-blocked", false).await;
    join_as(&mut admin, &room, PRIMARY_USER).await;
    let _ = send_groupchat(
        &mut admin,
        groupchat_xml(
            &room,
            "mention-blocked-1",
            "hey @peer",
            &[bare_of(PEER_USER)],
            None,
        ),
        "mention-blocked-1",
    )
    .await;
    barrier(&mut admin, &room).await;

    assert!(
        user_room_row(&server, PEER_USER, PEER_PASSWORD, &room)
            .await
            .is_none(),
        "XEP-0191: a user who blocked the sender gets no row for the sender's mention"
    );
    let _ = admin.close().await;
}

#[tokio::test]
async fn xep0430_mention_over_the_xep0513_count_cap_reaches_nobody() {
    let _guard = TEST_SERIAL.lock().await;
    let server = mention_server();
    let mut admin = primary_client(&server, "mention-cap").await;
    let room = create_channel(&mut admin, "mention-cap", false).await;
    join_as(&mut admin, &room, PRIMARY_USER).await;

    // Six targets exceed the default `mentions#count` of five, so every
    // mention in the message is ignored (XEP-0513 §304).
    let mut mentioned = vec![bare_of(PEER_USER)];
    mentioned.extend((1..=5).map(|index| bare_of(&format!("filler{index}"))));
    let _ = send_groupchat(
        &mut admin,
        groupchat_xml(&room, "mention-cap-1", "hey everyone", &mentioned, None),
        "mention-cap-1",
    )
    .await;
    barrier(&mut admin, &room).await;

    assert!(
        user_room_row(&server, PEER_USER, PEER_PASSWORD, &room)
            .await
            .is_none(),
        "a message over the mention cap must not project rows for mentioned non-members"
    );
    let _ = admin.close().await;
}

#[tokio::test]
async fn xep0430_mention_added_by_correction_reaches_nobody() {
    let _guard = TEST_SERIAL.lock().await;
    let server = mention_server();
    let mut admin = primary_client(&server, "mention-correct").await;
    let room = create_channel(&mut admin, "mention-correct", false).await;
    join_as(&mut admin, &room, PRIMARY_USER).await;

    let _ = send_groupchat(
        &mut admin,
        groupchat_xml(&room, "mention-correct-1", "hey", &[], None),
        "mention-correct-1",
    )
    .await;
    let _ = send_groupchat(
        &mut admin,
        groupchat_xml(
            &room,
            "mention-correct-2",
            "hey @peer",
            &[bare_of(PEER_USER)],
            Some("mention-correct-1"),
        ),
        "mention-correct-2",
    )
    .await;
    barrier(&mut admin, &room).await;

    assert!(
        user_room_row(&server, PEER_USER, PEER_PASSWORD, &room)
            .await
            .is_none(),
        "an XEP-0308 correction must not notify a newly mentioned non-member"
    );
    let _ = admin.close().await;
}

// ---------------------------------------------------------------------------
// Revisions reach the mentioned non-members the original reached
// ---------------------------------------------------------------------------

const NS_SID: &str = "urn:xmpp:sid:0";
const NS_WADDLE_INBOX: &str = "urn:waddle:inbox:0";
const NS_RETRACT: &str = "urn:xmpp:message-retract:1";
const NS_MODERATE: &str = "urn:xmpp:message-moderate:1";

/// `(unread, preview)` of the caller's inbox row for `room`.
async fn room_unread_and_preview(
    client: &mut WsXmppClient,
    room: &str,
    id: &str,
) -> Option<(String, Option<String>)> {
    client
        .send(&inbox_query_iq(id, None, Some(false), None))
        .await
        .expect("send inbox query");
    let frames = collect_inbox_response(client, id).await;
    frames
        .iter()
        .filter_map(|frame| Element::from_str(frame).ok())
        .filter(|message| message.name() == "message")
        .find_map(|message| {
            let entry = message
                .children()
                .find(|child| child.name() == "entry" && child.ns() == NS_INBOX)?;
            if entry.attr("jid") != Some(room) {
                return None;
            }
            let preview = message
                .children()
                .find(|child| child.name() == "metadata" && child.ns() == NS_WADDLE_INBOX)
                .and_then(|metadata| metadata.attr("preview"))
                .map(str::to_string);
            Some((
                entry.attr("unread").unwrap_or_default().to_string(),
                preview,
            ))
        })
}

/// Poll until the caller's row for `room` satisfies `done`; return it.
async fn wait_for_row<F: Fn(&(String, Option<String>)) -> bool>(
    client: &mut WsXmppClient,
    room: &str,
    done: F,
) -> (String, Option<String>) {
    let mut last = None;
    for attempt in 0..50 {
        last = room_unread_and_preview(client, room, &format!("row-{attempt}")).await;
        if last.as_ref().is_some_and(&done) {
            return last.expect("row present");
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    panic!("inbox row for {room} never reached the expected state; last: {last:?}");
}

fn room_stanza_id(reflection: &str, room: &str) -> String {
    Element::from_str(reflection)
        .expect("reflection XML")
        .children()
        .find(|child| {
            child.name() == "stanza-id" && child.ns() == NS_SID && child.attr("by") == Some(room)
        })
        .and_then(|stanza_id| stanza_id.attr("id"))
        .map(str::to_string)
        .expect("room-assigned stanza-id on the reflection")
}

/// Open channel, admin joined, and an original message that mentions the
/// offline peer and is already in the peer's inbox row. Returns the room,
/// the admin client, the peer client and the original's reflection.
async fn mentioned_peer_fixture(
    server: &TestServer,
    name: &str,
) -> (String, WsXmppClient, WsXmppClient, String) {
    let mut admin = primary_client(server, name).await;
    let room = create_channel(&mut admin, name, false).await;
    join_as(&mut admin, &room, PRIMARY_USER).await;
    let reflection = send_groupchat(
        &mut admin,
        groupchat_xml(
            &room,
            "secret-1",
            "secret @peer",
            &[bare_of(PEER_USER)],
            None,
        ),
        "secret-1",
    )
    .await;
    let mut peer = peer_client(server, &format!("{name}-peer")).await;
    let row = wait_for_row(&mut peer, &room, |(_, preview)| {
        preview.as_deref() == Some("secret @peer")
    })
    .await;
    assert_eq!(row.0, "1", "the original mention gives the peer one unread");
    (room, admin, peer, reflection)
}

#[tokio::test]
async fn xep0424_retraction_replaces_mentioned_non_member_row() {
    let _guard = TEST_SERIAL.lock().await;
    let server = mention_server();
    let (room, mut admin, mut peer, reflection) =
        mentioned_peer_fixture(&server, "revise-retract").await;
    let target = room_stanza_id(&reflection, &room);

    let retraction = Element::builder("message", CLIENT_NS)
        .attr(minidom::rxml::xml_ncname!("type").to_owned(), "groupchat")
        .attr(minidom::rxml::xml_ncname!("to").to_owned(), room.as_str())
        .attr(minidom::rxml::xml_ncname!("id").to_owned(), "retract-1")
        .append(
            Element::builder("retract", NS_RETRACT)
                .attr(minidom::rxml::xml_ncname!("id").to_owned(), target)
                .build(),
        )
        .append(
            Element::builder("body", CLIENT_NS)
                .append("/me retracted a previous message".to_string())
                .build(),
        )
        .build();
    let _ = send_groupchat(&mut admin, element_to_xml(retraction), "retract-1").await;

    let row = wait_for_row(&mut peer, &room, |(_, preview)| {
        preview.as_deref() != Some("secret @peer")
    })
    .await;
    assert_eq!(
        row.0, "1",
        "a retraction replaces the row's content without bumping unread"
    );
    let _ = peer.close().await;
    let _ = admin.close().await;
}

#[tokio::test]
async fn xep0425_moderation_replaces_mentioned_non_member_row() {
    let _guard = TEST_SERIAL.lock().await;
    let server = mention_server();
    let (room, mut admin, mut peer, reflection) =
        mentioned_peer_fixture(&server, "revise-moderate").await;
    let target = room_stanza_id(&reflection, &room);

    let moderate = Element::builder("iq", CLIENT_NS)
        .attr(minidom::rxml::xml_ncname!("type").to_owned(), "set")
        .attr(minidom::rxml::xml_ncname!("id").to_owned(), "moderate-1")
        .attr(minidom::rxml::xml_ncname!("to").to_owned(), room.as_str())
        .append(
            Element::builder("moderate", NS_MODERATE)
                .attr(minidom::rxml::xml_ncname!("id").to_owned(), target)
                .append(Element::builder("retract", NS_RETRACT).build())
                .build(),
        )
        .build();
    admin
        .send(&element_to_xml(moderate))
        .await
        .expect("send moderation");
    let result = admin
        .recv_matching(|frame| frame.contains("<iq") && frame.contains("moderate-1"))
        .await
        .expect("moderation result");
    assert!(
        result.contains("type='result'") || result.contains(r#"type="result""#),
        "moderation failed: {result}"
    );

    let row = wait_for_row(&mut peer, &room, |(_, preview)| {
        preview.as_deref() != Some("secret @peer")
    })
    .await;
    assert_eq!(
        row.0, "1",
        "a moderation replaces the row's content without bumping unread"
    );
    let _ = peer.close().await;
    let _ = admin.close().await;
}

/// A durable member with a live session: the owner, whose row shows the
/// peer's message as its last. Returns the room, both clients and the
/// message's room-assigned stanza-id.
async fn durable_member_fixture(
    server: &TestServer,
    name: &str,
) -> (String, WsXmppClient, WsXmppClient, String) {
    let mut admin = primary_client(server, name).await;
    let room = create_channel(&mut admin, name, false).await;
    join_as(&mut admin, &room, PRIMARY_USER).await;
    let mut peer = peer_client(server, &format!("{name}-peer")).await;
    join_as(&mut peer, &room, PEER_USER).await;
    let reflection = send_groupchat(
        &mut peer,
        groupchat_xml(&room, "doomed-1", "doomed text", &[], None),
        "doomed-1",
    )
    .await;
    let row = wait_for_row(&mut admin, &room, |(_, preview)| {
        preview.as_deref() == Some("doomed text")
    })
    .await;
    assert_eq!(row.0, "1");
    let target = room_stanza_id(&reflection, &room);
    (room, admin, peer, target)
}

/// The next live XEP-0430 push for `room` that no longer shows "doomed
/// text": `(unread, preview)`. No inbox query is sent, so the row can only
/// arrive as a push.
async fn revised_row_push(client: &mut WsXmppClient, room: &str) -> (String, Option<String>) {
    let frame = client
        .recv_matching(|frame| {
            frame.contains("<push")
                && frame.contains(NS_WADDLE_INBOX)
                && frame.contains(room)
                && !frame.contains("doomed text")
        })
        .await
        .expect("the revised row is pushed live");
    let message = Element::from_str(&frame).expect("push XML");
    let push = message
        .get_child("push", NS_WADDLE_INBOX)
        .expect("inbox push");
    let entry = push.get_child("entry", NS_INBOX).expect("entry");
    assert_eq!(entry.attr("jid"), Some(room));
    (
        entry.attr("unread").unwrap_or_default().to_string(),
        push.get_child("metadata", NS_WADDLE_INBOX)
            .and_then(|metadata| metadata.attr("preview"))
            .map(str::to_string),
    )
}

/// XEP-0424 §"Group Chats": a retraction of the row's last message clears
/// the preview on a durable member's live devices, without a new unread.
#[tokio::test]
async fn xep0424_room_retraction_pushes_the_cleared_preview_to_live_members() {
    let _guard = TEST_SERIAL.lock().await;
    let server = mention_server();
    let (room, mut admin, mut peer, target) = durable_member_fixture(&server, "live-retract").await;

    let retraction = Element::builder("message", CLIENT_NS)
        .attr(minidom::rxml::xml_ncname!("type").to_owned(), "groupchat")
        .attr(minidom::rxml::xml_ncname!("to").to_owned(), room.as_str())
        .attr(minidom::rxml::xml_ncname!("id").to_owned(), "retract-live")
        .append(
            Element::builder("retract", NS_RETRACT)
                .attr(minidom::rxml::xml_ncname!("id").to_owned(), target)
                .build(),
        )
        .build();
    let _ = send_groupchat(&mut peer, element_to_xml(retraction), "retract-live").await;

    assert_eq!(
        revised_row_push(&mut admin, &room).await,
        ("1".to_owned(), None),
        "the retraction clears the preview and is not a new unread message"
    );
    let _ = peer.close().await;
    let _ = admin.close().await;
}

/// XEP-0425: a moderation of the row's last message clears the preview on a
/// durable member's live devices, without a new unread.
#[tokio::test]
async fn xep0425_moderation_pushes_the_cleared_preview_to_live_members() {
    let _guard = TEST_SERIAL.lock().await;
    let server = mention_server();
    let (room, mut admin, peer, target) = durable_member_fixture(&server, "live-moderate").await;

    let moderate = Element::builder("iq", CLIENT_NS)
        .attr(minidom::rxml::xml_ncname!("type").to_owned(), "set")
        .attr(minidom::rxml::xml_ncname!("id").to_owned(), "moderate-live")
        .attr(minidom::rxml::xml_ncname!("to").to_owned(), room.as_str())
        .append(
            Element::builder("moderate", NS_MODERATE)
                .attr(minidom::rxml::xml_ncname!("id").to_owned(), target)
                .append(Element::builder("retract", NS_RETRACT).build())
                .build(),
        )
        .build();
    admin
        .send(&element_to_xml(moderate))
        .await
        .expect("send moderation");

    assert_eq!(
        revised_row_push(&mut admin, &room).await,
        ("1".to_owned(), None),
        "the moderation clears the preview and is not a new unread message"
    );
    let _ = peer.close().await;
    let _ = admin.close().await;
}

#[tokio::test]
async fn xep0308_correction_replaces_mentioned_non_member_row() {
    let _guard = TEST_SERIAL.lock().await;
    let server = mention_server();
    let (room, mut admin, mut peer, _reflection) =
        mentioned_peer_fixture(&server, "revise-correct").await;

    let _ = send_groupchat(
        &mut admin,
        groupchat_xml(&room, "secret-2", "fixed", &[], Some("secret-1")),
        "secret-2",
    )
    .await;

    let row = wait_for_row(&mut peer, &room, |(_, preview)| {
        preview.as_deref() == Some("fixed")
    })
    .await;
    assert_eq!(
        row.0, "1",
        "a correction replaces the row's content without bumping unread"
    );
    let _ = peer.close().await;
    let _ = admin.close().await;
}

#[tokio::test]
async fn xep0191_block_of_room_service_or_occupant_stops_mention_row() {
    let _guard = TEST_SERIAL.lock().await;
    let blockers = [
        ("dave", "dave-password-1"),
        ("erin", "erin-password-1"),
        ("frank", "frank-password-1"),
    ];
    let server = TestServer::start_with_extra_accounts(&[
        (PEER_USER, PEER_PASSWORD),
        blockers[0],
        blockers[1],
        blockers[2],
    ]);
    let mut admin = primary_client(&server, "mention-block-room").await;
    let room = create_channel(&mut admin, "mention-block-room", false).await;
    let service = room
        .split_once('@')
        .map(|(_, service)| service.to_string())
        .expect("room JID has a service domain");
    let occupant = format!("{room}/{PRIMARY_USER}");

    for ((user, password), blocked) in blockers.iter().zip([&room, &service, &occupant]) {
        let mut client = WsXmppClient::connect_and_auth(
            &server.ws_url(),
            DOMAIN,
            user,
            password,
            &format!("{user}-blocker"),
        )
        .await
        .expect("connect blocker");
        let block = Element::builder("iq", CLIENT_NS)
            .attr(minidom::rxml::xml_ncname!("type").to_owned(), "set")
            .attr(minidom::rxml::xml_ncname!("id").to_owned(), "block-1")
            .append(
                Element::builder("block", NS_BLOCKING)
                    .append(
                        Element::builder("item", NS_BLOCKING)
                            .attr(
                                minidom::rxml::xml_ncname!("jid").to_owned(),
                                blocked.as_str(),
                            )
                            .build(),
                    )
                    .build(),
            )
            .build();
        client
            .send(&element_to_xml(block))
            .await
            .expect("send block");
        client
            .recv_matching(|frame| frame.contains("block-1") && frame.contains("result"))
            .await
            .expect("block result");
        let _ = client.close().await;
    }

    join_as(&mut admin, &room, PRIMARY_USER).await;
    let mut mentioned: Vec<String> = blockers.iter().map(|(user, _)| bare_of(user)).collect();
    mentioned.push(bare_of(PEER_USER));
    let _ = send_groupchat(
        &mut admin,
        groupchat_xml(&room, "mention-blockers-1", "hey all", &mentioned, None),
        "mention-blockers-1",
    )
    .await;
    barrier(&mut admin, &room).await;

    assert!(
        user_room_row(&server, PEER_USER, PEER_PASSWORD, &room)
            .await
            .is_some(),
        "the non-blocking mentioned non-member still gets a row"
    );
    for ((user, password), blocked) in blockers.iter().zip([&room, &service, &occupant]) {
        assert!(
            user_room_row(&server, user, password, &room)
                .await
                .is_none(),
            "XEP-0191: {user} blocked {blocked}, so the mention gives them no row"
        );
    }
    let _ = admin.close().await;
}

// ---------------------------------------------------------------------------
// XEP-0333 chat markers → XEP-0430 read position
//
// "A Chat Marker of 'displayed' or 'acknowledged' causes the message to be
// read (and also causes all prior messages to be read by implication)"
// (XEP-0430 §Unread Messages), and XEP-0333 §Business Rules: markers only
// move forward, and a marker for a message not found in the chat is ignored.
// ---------------------------------------------------------------------------

fn marker_dm(to: &str, element: &str, id: &str) -> String {
    format!(
        r#"<message xmlns='{CLIENT_NS}' type='chat' to='{to}'><{element} xmlns='{NS_CHAT_MARKERS}' id='{id}'/></message>"#
    )
}

/// The `all-unread` attribute of a fresh inbox `<fin/>`.
async fn all_unread(client: &mut WsXmppClient, id: &str) -> String {
    client
        .send(&inbox_query_iq(id, None, Some(false), None))
        .await
        .expect("send inbox query");
    let frames = collect_inbox_response(client, id).await;
    parse_fin(frames.last().expect("fin"))
        .attr("all-unread")
        .unwrap_or_default()
        .to_string()
}

/// Poll until the conversation row shows `unread`, then return.
async fn wait_for_unread(client: &mut WsXmppClient, partner: &str, unread: &str) {
    wait_for_row(client, partner, |(count, _)| count == unread).await;
}

/// Give an ignored marker time to be (wrongly) applied, then assert the row
/// still shows `unread`.
async fn assert_unread_stays(client: &mut WsXmppClient, partner: &str, unread: &str, why: &str) {
    tokio::time::sleep(std::time::Duration::from_millis(400)).await;
    let row = room_unread_and_preview(client, partner, "stays")
        .await
        .expect("conversation row");
    assert_eq!(row.0, unread, "{why}");
}

/// The peer sends `count` DMs `dm-1..dm-N` to the primary user; returns the
/// primary client's inbox row key (the peer's bare JID).
async fn peer_sends_dms(
    primary: &mut WsXmppClient,
    peer: &mut WsXmppClient,
    count: usize,
) -> String {
    for index in 1..=count {
        send_dm(
            peer,
            primary,
            &bare_of(PRIMARY_USER),
            &format!("dm-{index}"),
            &format!("body {index}"),
        )
        .await;
    }
    let partner = bare_of(PEER_USER);
    wait_for_unread(primary, &partner, &count.to_string()).await;
    partner
}

#[tokio::test]
async fn xep0430_dm_displayed_marker_reads_through_the_marked_message_only() {
    let _guard = TEST_SERIAL.lock().await;
    let server = TestServer::start_with_extra_accounts(&[(PEER_USER, PEER_PASSWORD)]);
    let mut primary = primary_client(&server, "mk-dm").await;
    let mut peer = peer_client(&server, "mk-dm-peer").await;
    let partner = peer_sends_dms(&mut primary, &mut peer, 5).await;

    primary
        .send(&marker_dm(&partner, "displayed", "dm-2"))
        .await
        .expect("send marker");
    wait_for_unread(&mut primary, &partner, "3").await;
    assert_eq!(
        all_unread(&mut primary, "mk-dm-fin").await,
        "3",
        "fin all-unread reflects the partial read"
    );

    // XEP-0333 §Business Rules: a marker older than the read position is
    // redundant and ignored.
    primary
        .send(&marker_dm(&partner, "displayed", "dm-1"))
        .await
        .expect("send stale marker");
    assert_unread_stays(
        &mut primary,
        &partner,
        "3",
        "a stale marker must be ignored",
    )
    .await;

    // A marker for a message not in the chat is ignored.
    primary
        .send(&marker_dm(&partner, "displayed", "no-such-message"))
        .await
        .expect("send unknown marker");
    assert_unread_stays(
        &mut primary,
        &partner,
        "3",
        "a marker for an unknown message must be ignored",
    )
    .await;

    // Later markers still move forward, and never read later messages.
    primary
        .send(&marker_dm(&partner, "displayed", "dm-4"))
        .await
        .expect("send later marker");
    wait_for_unread(&mut primary, &partner, "1").await;

    let _ = primary.close().await;
    let _ = peer.close().await;
}

#[tokio::test]
async fn xep0430_dm_acknowledged_marker_reads_through_the_marked_message() {
    let _guard = TEST_SERIAL.lock().await;
    let server = TestServer::start_with_extra_accounts(&[(PEER_USER, PEER_PASSWORD)]);
    let mut primary = primary_client(&server, "mk-ack").await;
    let mut peer = peer_client(&server, "mk-ack-peer").await;
    let partner = peer_sends_dms(&mut primary, &mut peer, 3).await;

    primary
        .send(&marker_dm(&partner, "acknowledged", "dm-2"))
        .await
        .expect("send acknowledged marker");

    wait_for_unread(&mut primary, &partner, "1").await;

    let _ = primary.close().await;
    let _ = peer.close().await;
}

#[tokio::test]
async fn xep0333_dm_marker_resolves_the_peers_origin_id() {
    let _guard = TEST_SERIAL.lock().await;
    let server = TestServer::start_with_extra_accounts(&[(PEER_USER, PEER_PASSWORD)]);
    let mut primary = primary_client(&server, "mk-orig").await;
    let mut peer = peer_client(&server, "mk-orig-peer").await;
    for index in 1..=3 {
        peer.send(&format!(
            r#"<message xmlns='{CLIENT_NS}' type='chat' to='{}' id='wire-{index}'><body>body {index}</body><origin-id xmlns='{NS_SID}' id='origin-{index}'/></message>"#,
            bare_of(PRIMARY_USER)
        ))
        .await
        .expect("send dm with origin id");
        primary
            .recv_matching(|frame| frame.contains(&format!("wire-{index}")))
            .await
            .expect("dm delivered");
    }
    let partner = bare_of(PEER_USER);
    wait_for_unread(&mut primary, &partner, "3").await;

    primary
        .send(&marker_dm(&partner, "displayed", "origin-2"))
        .await
        .expect("send marker by origin id");

    wait_for_unread(&mut primary, &partner, "1").await;

    let _ = primary.close().await;
    let _ = peer.close().await;
}

#[tokio::test]
async fn xep0333_dm_marker_does_not_read_the_recipients_inbox() {
    let _guard = TEST_SERIAL.lock().await;
    let server = TestServer::start_with_extra_accounts(&[(PEER_USER, PEER_PASSWORD)]);
    let mut primary = primary_client(&server, "mk-rcpt").await;
    let mut peer = peer_client(&server, "mk-rcpt-peer").await;
    let partner = peer_sends_dms(&mut primary, &mut peer, 2).await;
    // The primary user also messages the peer, so the peer has an unread row.
    send_dm(
        &mut primary,
        &mut peer,
        &bare_of(PEER_USER),
        "back-1",
        "hello peer",
    )
    .await;
    let primary_bare = bare_of(PRIMARY_USER);
    wait_for_unread(&mut peer, &primary_bare, "1").await;

    // The primary user reading the peer's messages is the primary user's
    // read state; the peer's inbox is untouched.
    primary
        .send(&marker_dm(&partner, "displayed", "dm-2"))
        .await
        .expect("send marker");
    wait_for_unread(&mut primary, &partner, "0").await;
    assert_unread_stays(
        &mut peer,
        &primary_bare,
        "1",
        "a marker delivered to the peer reports the sender's read state",
    )
    .await;

    let _ = primary.close().await;
    let _ = peer.close().await;
}

#[tokio::test]
async fn xep0430_groupchat_markers_read_through_the_marked_message_only() {
    let _guard = TEST_SERIAL.lock().await;
    let server = mention_server();
    let mut admin = primary_client(&server, "mk-muc").await;
    let room = create_channel(&mut admin, "marker-room", false).await;
    join_as(&mut admin, &room, PRIMARY_USER).await;
    let mut peer = peer_client(&server, "mk-muc-peer").await;
    join_as(&mut peer, &room, PEER_USER).await;

    let mut stanza_ids = Vec::new();
    for index in 1..=5 {
        let id = format!("gc-{index}");
        let reflection = send_groupchat(
            &mut peer,
            groupchat_xml(&room, &id, &format!("body {index}"), &[], None),
            &id,
        )
        .await;
        stanza_ids.push(room_stanza_id(&reflection, &room));
    }
    wait_for_unread(&mut admin, &room, "5").await;

    let marker = |element: &str, id: &str| {
        format!(
            r#"<message xmlns='{CLIENT_NS}' type='groupchat' to='{room}'><{element} xmlns='{NS_CHAT_MARKERS}' id='{id}'/></message>"#
        )
    };
    admin
        .send(&marker("displayed", &stanza_ids[1]))
        .await
        .expect("send displayed marker");
    wait_for_unread(&mut admin, &room, "3").await;

    admin
        .send(&marker("displayed", &stanza_ids[0]))
        .await
        .expect("send stale marker");
    assert_unread_stays(&mut admin, &room, "3", "a stale marker must be ignored").await;

    admin
        .send(&marker("displayed", "not-a-stanza-id"))
        .await
        .expect("send unknown marker");
    assert_unread_stays(
        &mut admin,
        &room,
        "3",
        "a marker for an unknown message must be ignored",
    )
    .await;

    admin
        .send(&marker("acknowledged", &stanza_ids[3]))
        .await
        .expect("send acknowledged marker");
    wait_for_unread(&mut admin, &room, "1").await;

    let _ = admin.close().await;
    let _ = peer.close().await;
}

// ---------------------------------------------------------------------------
// Revisions are not new messages: XEP-0308 corrections, XEP-0444 reactions
// and XEP-0424 retractions never count as unread. A correction or retraction
// of the conversation's last message rewrites the row's preview.
// ---------------------------------------------------------------------------

const NS_REACTIONS: &str = "urn:xmpp:reactions:0";

/// A chat message from the peer to the primary user carrying `payload`.
async fn peer_sends_revision(
    peer: &mut WsXmppClient,
    primary: &mut WsXmppClient,
    id: &str,
    body: Option<&str>,
    payload: Element,
) {
    let mut message = Element::builder("message", CLIENT_NS)
        .attr(minidom::rxml::xml_ncname!("type").to_owned(), "chat")
        .attr(
            minidom::rxml::xml_ncname!("to").to_owned(),
            bare_of(PRIMARY_USER),
        )
        .attr(minidom::rxml::xml_ncname!("id").to_owned(), id)
        .append(payload);
    if let Some(body) = body {
        message = message.append(
            Element::builder("body", CLIENT_NS)
                .append(body.to_string())
                .build(),
        );
    }
    peer.send(&element_to_xml(message.build()))
        .await
        .expect("send revision");
    primary
        .recv_matching(|frame| frame.contains(id))
        .await
        .expect("revision delivered");
}

/// `<name xmlns=ns id=target/>`, the shape XEP-0308, XEP-0424 and XEP-0444
/// share; `reaction` adds one XEP-0444 `<reaction/>`.
fn referencing(name: &str, ns: &str, target: &str, reaction: Option<&str>) -> Element {
    let mut element =
        Element::builder(name, ns).attr(minidom::rxml::xml_ncname!("id").to_owned(), target);
    if let Some(reaction) = reaction {
        element = element.append(
            Element::builder("reaction", ns)
                .append(reaction.to_string())
                .build(),
        );
    }
    element.build()
}

#[tokio::test]
async fn xep0430_dm_revisions_do_not_count_as_unread() {
    let _guard = TEST_SERIAL.lock().await;
    let server = TestServer::start_with_extra_accounts(&[(PEER_USER, PEER_PASSWORD)]);
    let mut primary = primary_client(&server, "rev-dm").await;
    let mut peer = peer_client(&server, "rev-dm-peer").await;
    let partner = peer_sends_dms(&mut primary, &mut peer, 2).await;

    // XEP-0308: the corrected text of the last message becomes the preview.
    peer_sends_revision(
        &mut peer,
        &mut primary,
        "fix-1",
        Some("edited"),
        referencing("replace", NS_CORRECT, "dm-2", None),
    )
    .await;
    let row = wait_for_row(&mut primary, &partner, |(_, preview)| {
        preview.as_deref() == Some("edited")
    })
    .await;
    assert_eq!(row.0, "2", "a correction is not a new unread message");

    // XEP-0444: a reaction changes neither the count nor the preview.
    peer_sends_revision(
        &mut peer,
        &mut primary,
        "react-1",
        None,
        referencing("reactions", NS_REACTIONS, "dm-1", Some("+1")),
    )
    .await;
    assert_unread_stays(&mut primary, &partner, "2", "a reaction is not unread").await;
    let row = room_unread_and_preview(&mut primary, &partner, "after-react")
        .await
        .expect("row");
    assert_eq!(row.1.as_deref(), Some("edited"), "a reaction is no preview");

    // XEP-0424: retracting the last message removes its text from the row.
    peer_sends_revision(
        &mut peer,
        &mut primary,
        "retract-1",
        Some("This person attempted to retract a previous message."),
        referencing("retract", NS_RETRACT, "dm-2", None),
    )
    .await;
    let row = wait_for_row(&mut primary, &partner, |(_, preview)| {
        preview.as_deref() != Some("edited")
    })
    .await;
    assert_eq!(row.0, "2", "a retraction is not a new unread message");

    // Mark-read clears the row.
    let mark_read = Element::builder("iq", CLIENT_NS)
        .attr(minidom::rxml::xml_ncname!("type").to_owned(), "set")
        .attr(minidom::rxml::xml_ncname!("id").to_owned(), "mr-1")
        .append(
            Element::builder("mark-read", NS_WADDLE_INBOX)
                .attr(
                    minidom::rxml::xml_ncname!("partner").to_owned(),
                    partner.as_str(),
                )
                .build(),
        )
        .build();
    primary
        .send(&element_to_xml(mark_read))
        .await
        .expect("send mark-read");
    wait_for_unread(&mut primary, &partner, "0").await;
    // The read position is now the last message: a marker for an earlier
    // one is stale and must not disturb the row.
    primary
        .send(&marker_dm(&partner, "displayed", "dm-1"))
        .await
        .expect("send stale marker");
    assert_unread_stays(&mut primary, &partner, "0", "mark-read reads everything").await;

    let _ = primary.close().await;
    let _ = peer.close().await;
}

#[tokio::test]
async fn xep0444_room_reaction_leaves_the_inbox_row_alone() {
    let _guard = TEST_SERIAL.lock().await;
    let server = mention_server();
    let (room, mut admin, mut peer, _reflection) =
        mentioned_peer_fixture(&server, "revise-react").await;

    let reaction = Element::builder("message", CLIENT_NS)
        .attr(minidom::rxml::xml_ncname!("type").to_owned(), "groupchat")
        .attr(minidom::rxml::xml_ncname!("to").to_owned(), room.as_str())
        .attr(minidom::rxml::xml_ncname!("id").to_owned(), "react-1")
        .append(referencing(
            "reactions",
            NS_REACTIONS,
            "secret-1",
            Some("+1"),
        ))
        .build();
    let _ = send_groupchat(&mut admin, element_to_xml(reaction), "react-1").await;

    assert_unread_stays(&mut peer, &room, "1", "a reaction is not unread").await;
    let row = room_unread_and_preview(&mut peer, &room, "after-react")
        .await
        .expect("row");
    assert_eq!(row.1.as_deref(), Some("secret @peer"));
    let _ = peer.close().await;
    let _ = admin.close().await;
}

/// A banned account can no longer open the room: its inbox rows go with the
/// access, so they stop counting towards its unread totals.
#[tokio::test]
async fn xep0430_ban_removes_the_banned_accounts_room_row() {
    let _guard = TEST_SERIAL.lock().await;
    let server = mention_server();
    let (room, mut admin, mut peer, _reflection) = mentioned_peer_fixture(&server, "ban-row").await;
    admin_command(
        &mut admin,
        NODE_CHANNELS_SET_AFFILIATION,
        "ban-peer",
        &[
            ("channel_jid", room.as_str()),
            ("member_jid", bare_of(PEER_USER).as_str()),
            ("affiliation", "outcast"),
        ],
    )
    .await;
    assert!(
        room_unread_and_preview(&mut peer, &room, "after-ban")
            .await
            .is_none(),
        "the ban deletes the banned account's row for the room"
    );
    assert_eq!(all_unread(&mut peer, "after-ban-fin").await, "0");
    let _ = peer.close().await;
    let _ = admin.close().await;
}

// ---------------------------------------------------------------------------
// XEP-0490: "marking a chat as displayed on one device should mark that chat
// as displayed on all devices" — an MDS publish moves the inbox read position
// like an XEP-0333 displayed marker; a stanza-id not found in the chat is
// ignored (§Business Rules).
// ---------------------------------------------------------------------------

const NS_PUBSUB: &str = "http://jabber.org/protocol/pubsub";
const NS_MDS: &str = "urn:xmpp:mds:displayed:0";

async fn publish_mds(client: &mut WsXmppClient, id: &str, chat: &str, stanza_id: &str) {
    let iq = Element::builder("iq", CLIENT_NS)
        .attr(minidom::rxml::xml_ncname!("type").to_owned(), "set")
        .attr(minidom::rxml::xml_ncname!("id").to_owned(), id)
        .append(
            Element::builder("pubsub", NS_PUBSUB)
                .append(
                    Element::builder("publish", NS_PUBSUB)
                        .attr(minidom::rxml::xml_ncname!("node").to_owned(), NS_MDS)
                        .append(
                            Element::builder("item", NS_PUBSUB)
                                .attr(minidom::rxml::xml_ncname!("id").to_owned(), chat)
                                .append(
                                    Element::builder("displayed", NS_MDS)
                                        .append(
                                            Element::builder("stanza-id", NS_SID)
                                                .attr(
                                                    minidom::rxml::xml_ncname!("by").to_owned(),
                                                    bare_of(PRIMARY_USER),
                                                )
                                                .attr(
                                                    minidom::rxml::xml_ncname!("id").to_owned(),
                                                    stanza_id,
                                                )
                                                .build(),
                                        )
                                        .build(),
                                )
                                .build(),
                        )
                        .build(),
                )
                .build(),
        )
        .build();
    client.send(&element_to_xml(iq)).await.expect("publish mds");
    let result = client
        .recv_matching(|frame| frame.contains("<iq") && frame.contains(id))
        .await
        .expect("publish result");
    assert!(
        result.contains("type='result'") || result.contains(r#"type="result""#),
        "MDS publish failed: {result}"
    );
}

#[tokio::test]
async fn xep0490_mds_publish_reads_the_inbox_row_through_the_named_message() {
    let _guard = TEST_SERIAL.lock().await;
    let server = TestServer::start_with_extra_accounts(&[(PEER_USER, PEER_PASSWORD)]);
    let mut primary = primary_client(&server, "mds-dm").await;
    let mut peer = peer_client(&server, "mds-dm-peer").await;
    let me = bare_of(PRIMARY_USER);
    let partner = bare_of(PEER_USER);
    let mut archive_ids = Vec::new();
    for index in 1..=3 {
        let id = format!("dm-{index}");
        peer.send(&format!(
            r#"<message xmlns='{CLIENT_NS}' type='chat' to='{me}' id='{id}'><body>body {index}</body></message>"#
        ))
        .await
        .expect("send dm");
        let delivered = primary
            .recv_matching(|frame| frame.contains(&id))
            .await
            .expect("dm delivered");
        archive_ids.push(room_stanza_id(&delivered, &me));
    }
    wait_for_unread(&mut primary, &partner, "3").await;

    publish_mds(&mut primary, "mds-unknown", &partner, "no-such-archive-id").await;
    assert_unread_stays(
        &mut primary,
        &partner,
        "3",
        "an unknown stanza-id is ignored",
    )
    .await;

    publish_mds(&mut primary, "mds-2", &partner, &archive_ids[1]).await;
    wait_for_unread(&mut primary, &partner, "1").await;

    // The displayed state only moves forward.
    publish_mds(&mut primary, "mds-1", &partner, &archive_ids[0]).await;
    assert_unread_stays(&mut primary, &partner, "1", "an older MDS state is ignored").await;

    let _ = primary.close().await;
    let _ = peer.close().await;
}

#[tokio::test]
async fn xep0430_account_disco_info_advertises_the_inbox() {
    let _guard = TEST_SERIAL.lock().await;
    let server = TestServer::start();
    let mut primary = primary_client(&server, "mk-disco").await;

    for (id, target) in [
        ("disco-account", bare_of(PRIMARY_USER)),
        ("disco-server", DOMAIN.to_string()),
    ] {
        primary
            .send(&format!(
                r#"<iq xmlns='{CLIENT_NS}' type='get' id='{id}' to='{target}'><query xmlns='http://jabber.org/protocol/disco#info'/></iq>"#
            ))
            .await
            .expect("send disco#info");
        let response = primary
            .recv_matching(|frame| frame.contains("<iq") && frame.contains(id))
            .await
            .expect("disco#info response");
        let query = Element::from_str(&response)
            .expect("disco#info XML")
            .children()
            .find(|child| child.name() == "query")
            .cloned()
            .expect("disco#info query");
        assert!(
            query
                .children()
                .any(|child| child.name() == "feature" && child.attr("var") == Some(NS_INBOX)),
            "{target} disco#info must advertise {NS_INBOX}: {response}"
        );
    }

    let _ = primary.close().await;
}

// ---------------------------------------------------------------------------
// Database projection storage: read position, row removal, thread replies.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn database_inbox_storage_reads_through_and_removes_rows() {
    use waddle_xmpp::inbox::storage::InboxStorage;
    use waddle_xmpp::inbox::{ConversationKind, InboxEntry};
    use waddle_xmpp::mam::ArchiveOrdinal;

    let storage = waddle_server::inbox::DatabaseInboxStorage::from_database(
        waddle_server::db::Database::in_memory("inbox-storage")
            .await
            .expect("db"),
    )
    .await
    .expect("inbox storage");
    let jid = |raw: &str| raw.parse::<jid::BareJid>().expect("jid");
    let (me, other) = (jid("me@example.com"), jid("other@example.com"));
    let (room, kept) = (jid("room@muc.example.com"), jid("kept@muc.example.com"));
    for user in [&me, &other] {
        for partner in [&room, &kept] {
            for (stanza, thread) in [
                ("s1", None),
                ("s2", Some("t1")),
                ("s3", Some("t1")),
                ("s3", Some("t1")),
            ] {
                let mut entry =
                    InboxEntry::new(partner.clone(), ConversationKind::MucRoom, stanza, 100);
                if let Some(thread) = thread {
                    entry = entry.with_thread(thread);
                }
                storage.upsert(user, entry, true).await.expect("upsert");
            }
        }
    }
    let thread = storage
        .get(&me, &room, Some("t1"))
        .await
        .expect("get")
        .expect("thread row");
    assert_eq!(
        thread.reply_count, 1,
        "re-projecting the same message is not another reply"
    );

    let later = ArchiveOrdinal::from_storage(7).expect("ordinal");
    let earlier = ArchiveOrdinal::from_storage(3).expect("ordinal");
    let read = storage
        .mark_read_at(&me, &room, None, later)
        .await
        .expect("mark read")
        .expect("row");
    assert_eq!(read.unread, 0);
    storage
        .mark_read_at(&me, &room, None, earlier)
        .await
        .expect("mark read");
    assert_eq!(
        storage
            .read_position(&me, &room, None)
            .await
            .expect("position"),
        Some(later),
        "the read position never moves back"
    );

    assert_eq!(
        storage
            .delete_conversation(&me, &room)
            .await
            .expect("delete"),
        2
    );
    assert!(storage.get(&me, &room, None).await.expect("get").is_none());
    assert!(storage
        .list_threads(&me, &room)
        .await
        .expect("threads")
        .is_empty());
    assert!(storage.get(&me, &kept, None).await.expect("get").is_some());
    assert_eq!(
        storage.delete_room(&room).await.expect("delete"),
        vec![other.clone()]
    );
    assert!(storage
        .get(&other, &room, Some("t1"))
        .await
        .expect("get")
        .is_none());
    assert!(storage
        .get(&other, &kept, Some("t1"))
        .await
        .expect("get")
        .is_some());
}
