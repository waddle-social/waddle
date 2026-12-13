//! XEP-0045 §7.2.1 / §10.1.2 password-protected rooms over WebSocket.
//!
//! An owner makes a room password-protected through the
//! `muc#roomconfig_passwordprotectedroom` / `muc#roomconfig_roomsecret`
//! fields of the owner configuration form. The service then denies entry to a
//! joiner whose presence carries no `<password/>` (or a wrong one) with
//! `<not-authorized/>`, advertises `muc_passwordprotected` in place of
//! `muc_unsecured`, stores the password only as a hash, and never returns it:
//! not in the configuration form, service discovery, or the archive.

use tokio::sync::Mutex;
use waddle_ws_test_support as ws_common;
use ws_common::{TestServer, WsXmppClient};
use xmpp_parsers::minidom::{self, Element};

const DOMAIN: &str = "localhost";
const ADMIN: &str = "admin";
const BOB: &str = "bob";
const CAROL: &str = "carol";
const NS_CLIENT: &str = "jabber:client";
const NS_COMMANDS: &str = "http://jabber.org/protocol/commands";
const NS_DATA: &str = "jabber:x:data";
const NODE_CHANNELS_CREATE: &str = "urn:waddle:admin:channels:create:0";
const NODE_CHANNELS_UPDATE: &str = "urn:waddle:admin:channels:update:0";
const NODE_CHANNELS_LIST: &str = "urn:waddle:admin:channels:list:0";
const NS_DISCO_INFO: &str = "http://jabber.org/protocol/disco#info";
const NS_MAM: &str = "urn:xmpp:mam:2";
const NS_MUC: &str = "http://jabber.org/protocol/muc";
const NS_MUC_OWNER: &str = "http://jabber.org/protocol/muc#owner";
const NS_STANZAS: &str = "urn:ietf:params:xml:ns:xmpp-stanzas";
const ROOMCONFIG: &str = "http://jabber.org/protocol/muc#roomconfig";
const FIELD_PROTECTED: &str = "muc#roomconfig_passwordprotectedroom";
const FIELD_SECRET: &str = "muc#roomconfig_roomsecret";
const SECRET: &str = "cauldronburn-9f3a";

// Each test spawns a fresh waddle-server binary; serialize so the harness
// temp-port slot does not race when several tests run in parallel.
static TEST_SERIAL: Mutex<()> = Mutex::const_new(());

async fn send(client: &mut WsXmppClient, element: Element) {
    client
        .send(&String::from(&element))
        .await
        .expect("send stanza");
}

async fn connect(server: &TestServer, user: &str, password: &str, resource: &str) -> WsXmppClient {
    WsXmppClient::connect_and_auth(&server.ws_url(), DOMAIN, user, password, resource)
        .await
        .expect("connect and auth")
}

fn join_presence(room: &str, nick: &str, password: Option<&str>) -> Element {
    let mut x = Element::builder("x", NS_MUC);
    if let Some(password) = password {
        x = x.append(
            Element::builder("password", NS_MUC)
                .append(password)
                .build(),
        );
    }
    Element::builder("presence", NS_CLIENT)
        .attr(
            minidom::rxml::xml_ncname!("to").to_owned(),
            format!("{room}/{nick}"),
        )
        .append(x.build())
        .build()
}

fn has_from(element: &Element, from: &str) -> bool {
    element.attr("from") == Some(from)
}

/// Join and return the self-presence, draining the join sequence through the
/// room subject.
async fn join_ok(
    client: &mut WsXmppClient,
    room: &str,
    nick: &str,
    password: Option<&str>,
) -> Element {
    send(client, join_presence(room, nick, password)).await;
    let occupant = format!("{room}/{nick}");
    let frame = client
        .recv_matching(|frame| {
            frame
                .parse::<Element>()
                .is_ok_and(|element| element.name() == "presence" && has_from(&element, &occupant))
        })
        .await
        .expect("answer to the join");
    let answer: Element = frame.parse().expect("join answer");
    assert_ne!(
        answer.attr("type"),
        Some("error"),
        "the join must be admitted: {}",
        String::from(&answer)
    );
    client
        .recv_until(|frame| frame.contains("<subject"))
        .await
        .expect("join sequence ends with the subject");
    answer
}

/// Join and return the presence error the service answers.
async fn join_denied(
    client: &mut WsXmppClient,
    room: &str,
    nick: &str,
    password: Option<&str>,
) -> Element {
    send(client, join_presence(room, nick, password)).await;
    let frame = client
        .recv_matching(|frame| {
            frame.parse::<Element>().is_ok_and(|element| {
                element.name() == "presence" && element.attr("type") == Some("error")
            })
        })
        .await
        .expect("presence error");
    frame.parse().expect("presence error element")
}

/// XEP-0045 §7.2.1: the refusal is a presence of type `error` from the
/// occupant JID whose `<error type='auth'/>` holds `<not-authorized/>`.
fn assert_not_authorized(error_presence: &Element, room: &str, nick: &str) {
    let xml = String::from(error_presence);
    assert_eq!(
        error_presence.attr("from"),
        Some(format!("{room}/{nick}").as_str()),
        "{xml}"
    );
    let error = error_presence
        .children()
        .find(|child| child.name() == "error")
        .unwrap_or_else(|| panic!("presence error without <error>: {xml}"));
    assert_eq!(error.attr("type"), Some("auth"), "{xml}");
    assert!(
        error.has_child("join-rejected", "urn:waddle:muc:0"),
        "{xml}"
    );
    assert!(
        error
            .children()
            .any(|child| child.name() == "not-authorized" && child.ns() == NS_STANZAS),
        "XEP-0045 §7.2.1: a missing or wrong password is <not-authorized/>: {xml}"
    );
}

fn field(var: &str, field_type: &str, value: &str) -> Element {
    Element::builder("field", NS_DATA)
        .attr(minidom::rxml::xml_ncname!("var").to_owned(), var)
        .attr(minidom::rxml::xml_ncname!("type").to_owned(), field_type)
        .append(Element::builder("value", NS_DATA).append(value).build())
        .build()
}

fn owner_iq(id: &str, room: &str, kind: &str, form: Option<Element>) -> Element {
    let mut query = Element::builder("query", NS_MUC_OWNER);
    if let Some(form) = form {
        query = query.append(form);
    }
    Element::builder("iq", NS_CLIENT)
        .attr(minidom::rxml::xml_ncname!("type").to_owned(), kind)
        .attr(minidom::rxml::xml_ncname!("id").to_owned(), id)
        .attr(minidom::rxml::xml_ncname!("to").to_owned(), room)
        .append(query.build())
        .build()
}

fn submit_form(fields: Vec<Element>) -> Element {
    let mut form = Element::builder("x", NS_DATA)
        .attr(minidom::rxml::xml_ncname!("type").to_owned(), "submit")
        .append(field("FORM_TYPE", "hidden", ROOMCONFIG));
    for field in fields {
        form = form.append(field);
    }
    form.build()
}

async fn recv_iq(client: &mut WsXmppClient, id: &str) -> Element {
    let frame = client
        .recv_matching(|frame| {
            frame
                .parse::<Element>()
                .is_ok_and(|element| element.name() == "iq" && element.attr("id") == Some(id))
        })
        .await
        .expect("IQ response");
    frame.parse().expect("IQ response element")
}

async fn assert_iq_result(client: &mut WsXmppClient, id: &str) {
    let response = recv_iq(client, id).await;
    assert_eq!(
        response.attr("type"),
        Some("result"),
        "{}",
        String::from(&response)
    );
}

/// Submit an owner configuration form carrying the two password fields.
async fn configure_password(
    owner: &mut WsXmppClient,
    room: &str,
    id: &str,
    protected: bool,
    secret: Option<&str>,
) -> Element {
    let mut fields = vec![field(
        FIELD_PROTECTED,
        "boolean",
        if protected { "1" } else { "0" },
    )];
    if let Some(secret) = secret {
        fields.push(field(FIELD_SECRET, "text-private", secret));
    }
    send(owner, owner_iq(id, room, "set", Some(submit_form(fields)))).await;
    recv_iq(owner, id).await
}

async fn owner_form(owner: &mut WsXmppClient, room: &str, id: &str) -> Element {
    send(owner, owner_iq(id, room, "get", None)).await;
    let reply = recv_iq(owner, id).await;
    assert_eq!(
        reply.attr("type"),
        Some("result"),
        "{}",
        String::from(&reply)
    );
    reply
}

fn form_field<'a>(reply: &'a Element, var: &str) -> &'a Element {
    reply
        .get_child("query", NS_MUC_OWNER)
        .and_then(|query| query.get_child("x", NS_DATA))
        .and_then(|form| {
            form.children()
                .find(|child| child.name() == "field" && child.attr("var") == Some(var))
        })
        .unwrap_or_else(|| panic!("form lacks {var}: {}", String::from(reply)))
}

async fn disco_features(client: &mut WsXmppClient, room: &str, id: &str) -> (Element, Vec<String>) {
    send(
        client,
        Element::builder("iq", NS_CLIENT)
            .attr(minidom::rxml::xml_ncname!("type").to_owned(), "get")
            .attr(minidom::rxml::xml_ncname!("id").to_owned(), id)
            .attr(minidom::rxml::xml_ncname!("to").to_owned(), room)
            .append(Element::builder("query", NS_DISCO_INFO).build())
            .build(),
    )
    .await;
    let reply = recv_iq(client, id).await;
    assert_eq!(
        reply.attr("type"),
        Some("result"),
        "{}",
        String::from(&reply)
    );
    let features = reply
        .get_child("query", NS_DISCO_INFO)
        .map(|query| {
            query
                .children()
                .filter(|child| child.name() == "feature")
                .filter_map(|feature| feature.attr("var").map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    (reply, features)
}

fn unique_room() -> String {
    format!("pw-{}@muc.{DOMAIN}", uuid::Uuid::new_v4())
}

struct Fixture {
    _server: TestServer,
    admin: WsXmppClient,
    bob: WsXmppClient,
    carol: WsXmppClient,
}

async fn fixture() -> (Fixture, tokio::sync::MutexGuard<'static, ()>) {
    let guard = TEST_SERIAL.lock().await;
    let bob_pass = format!("bob-pass-{}", uuid::Uuid::new_v4());
    let carol_pass = format!("carol-pass-{}", uuid::Uuid::new_v4());
    let server = TestServer::start_with_extra_accounts(&[(BOB, &bob_pass), (CAROL, &carol_pass)]);
    let admin_pass = server.fixed_account_password().to_string();
    let admin = connect(&server, ADMIN, &admin_pass, "pw-admin").await;
    let bob = connect(&server, BOB, &bob_pass, "pw-bob").await;
    let carol = connect(&server, CAROL, &carol_pass, "pw-carol").await;
    (
        Fixture {
            _server: server,
            admin,
            bob,
            carol,
        },
        guard,
    )
}

/// Create `room` as `admin` (its owner) and unlock it with an instant-room
/// request.
async fn create_room(admin: &mut WsXmppClient, room: &str) {
    join_ok(admin, room, ADMIN, None).await;
    send(
        admin,
        owner_iq("instant", room, "set", Some(submit_form(Vec::new()))),
    )
    .await;
    assert_iq_result(admin, "instant").await;
}

/// §10.1.2: the form offers both password fields; the boolean reports the
/// room's state and `muc#roomconfig_roomsecret` is a `text-private` field
/// that never carries a value.
#[tokio::test]
async fn owner_form_offers_password_fields_without_echoing_the_secret() {
    let (mut f, _guard) = fixture().await;
    let room = unique_room();
    create_room(&mut f.admin, &room).await;

    let reply = owner_form(&mut f.admin, &room, "form-open").await;
    let protected = form_field(&reply, FIELD_PROTECTED);
    assert_eq!(protected.attr("type"), Some("boolean"));
    assert_eq!(
        protected
            .get_child("value", NS_DATA)
            .map(Element::text)
            .as_deref(),
        Some("0"),
        "a new room is unsecured"
    );
    let secret = form_field(&reply, FIELD_SECRET);
    assert_eq!(secret.attr("type"), Some("text-private"));
    assert!(secret.get_child("value", NS_DATA).is_none());

    let result = configure_password(&mut f.admin, &room, "set-pw", true, Some(SECRET)).await;
    assert_eq!(
        result.attr("type"),
        Some("result"),
        "{}",
        String::from(&result)
    );

    let reply = owner_form(&mut f.admin, &room, "form-protected").await;
    let protected = form_field(&reply, FIELD_PROTECTED);
    assert_eq!(
        protected
            .get_child("value", NS_DATA)
            .map(Element::text)
            .as_deref(),
        Some("1")
    );
    assert!(
        !String::from(&reply).contains(SECRET),
        "the configuration form never echoes the password: {}",
        String::from(&reply)
    );
    let secret = form_field(&reply, FIELD_SECRET);
    assert!(
        secret.get_child("value", NS_DATA).is_none(),
        "{}",
        String::from(secret)
    );
}

/// §7.2.1: no password and a wrong password are `<not-authorized/>`; the
/// correct one enters. Entry applies to every joiner, and an occupant already
/// in the room is not challenged again when it changes its presence.
#[tokio::test]
async fn join_requires_the_room_password() {
    let (mut f, _guard) = fixture().await;
    let room = unique_room();
    create_room(&mut f.admin, &room).await;
    let result = configure_password(&mut f.admin, &room, "set-pw", true, Some(SECRET)).await;
    assert_eq!(
        result.attr("type"),
        Some("result"),
        "{}",
        String::from(&result)
    );

    let missing = join_denied(&mut f.bob, &room, BOB, None).await;
    assert_not_authorized(&missing, &room, BOB);
    let wrong = join_denied(&mut f.bob, &room, BOB, Some("not-the-password")).await;
    assert_not_authorized(&wrong, &room, BOB);
    // A prefix or an extension of the password is a different password.
    let near = join_denied(&mut f.bob, &room, BOB, Some(&SECRET[..SECRET.len() - 1])).await;
    assert_not_authorized(&near, &room, BOB);

    join_ok(&mut f.bob, &room, BOB, Some(SECRET)).await;

    // An available-presence update by a seated occupant carries no
    // password and is not an entry.
    send(
        &mut f.bob,
        Element::builder("presence", NS_CLIENT)
            .attr(
                minidom::rxml::xml_ncname!("to").to_owned(),
                format!("{room}/{BOB}"),
            )
            .append(Element::builder("show", NS_CLIENT).append("away").build())
            .build(),
    )
    .await;
    let reflected = f
        .bob
        .recv_matching(|frame| {
            frame.parse::<Element>().is_ok_and(|element| {
                element.name() == "presence" && has_from(&element, &format!("{room}/{BOB}"))
            })
        })
        .await
        .expect("presence update is reflected");
    assert_ne!(
        reflected.parse::<Element>().expect("presence").attr("type"),
        Some("error"),
        "{reflected}"
    );

    // The secret is for entry, not for anyone else's session.
    let carol = join_denied(&mut f.carol, &room, CAROL, None).await;
    assert_not_authorized(&carol, &room, CAROL);
}

/// §6.4: a password-protected room advertises `muc_passwordprotected` and
/// not `muc_unsecured`; the password is not in the discovery response.
#[tokio::test]
async fn disco_info_advertises_password_protection_without_the_secret() {
    let (mut f, _guard) = fixture().await;
    let room = unique_room();
    create_room(&mut f.admin, &room).await;

    let (_, features) = disco_features(&mut f.admin, &room, "disco-open").await;
    assert!(
        features.iter().any(|var| var == "muc_unsecured"),
        "{features:?}"
    );
    assert!(
        !features.iter().any(|var| var == "muc_passwordprotected"),
        "{features:?}"
    );

    let result = configure_password(&mut f.admin, &room, "set-pw", true, Some(SECRET)).await;
    assert_eq!(
        result.attr("type"),
        Some("result"),
        "{}",
        String::from(&result)
    );

    let (reply, features) = disco_features(&mut f.admin, &room, "disco-protected").await;
    assert!(
        features.iter().any(|var| var == "muc_passwordprotected"),
        "{features:?}"
    );
    assert!(
        !features.iter().any(|var| var == "muc_unsecured"),
        "{features:?}"
    );
    assert!(!String::from(&reply).contains(SECRET));

    // A non-member may ask for the same features; it learns the password is
    // required, not what it is.
    let (reply, features) = disco_features(&mut f.bob, &room, "disco-bob").await;
    assert!(
        features.iter().any(|var| var == "muc_passwordprotected"),
        "{features:?}"
    );
    assert!(!String::from(&reply).contains(SECRET));
}

/// §10.1.2: a new password replaces the old one; clearing the protection
/// flag removes the password and the room is unsecured again.
#[tokio::test]
async fn password_change_and_removal_take_effect_for_the_next_join() {
    let (mut f, _guard) = fixture().await;
    let room = unique_room();
    create_room(&mut f.admin, &room).await;
    configure_password(&mut f.admin, &room, "set-1", true, Some(SECRET)).await;

    // Re-submitting the form without the (never echoed) secret keeps it: an
    // unedited round trip does not lock the owner or the room.
    let kept = configure_password(&mut f.admin, &room, "keep", true, None).await;
    assert_eq!(kept.attr("type"), Some("result"), "{}", String::from(&kept));
    let denied = join_denied(&mut f.bob, &room, BOB, None).await;
    assert_not_authorized(&denied, &room, BOB);
    join_ok(&mut f.bob, &room, BOB, Some(SECRET)).await;
    send(
        &mut f.bob,
        Element::builder("presence", NS_CLIENT)
            .attr(
                minidom::rxml::xml_ncname!("to").to_owned(),
                format!("{room}/{BOB}"),
            )
            .attr(minidom::rxml::xml_ncname!("type").to_owned(), "unavailable")
            .build(),
    )
    .await;
    f.bob
        .recv_matching(|frame| {
            frame.parse::<Element>().is_ok_and(|element| {
                element.name() == "presence" && element.attr("type") == Some("unavailable")
            })
        })
        .await
        .expect("bob leaves");

    // Change.
    let changed = "second-secret-42";
    let result = configure_password(&mut f.admin, &room, "set-2", true, Some(changed)).await;
    assert_eq!(
        result.attr("type"),
        Some("result"),
        "{}",
        String::from(&result)
    );
    let old = join_denied(&mut f.bob, &room, BOB, Some(SECRET)).await;
    assert_not_authorized(&old, &room, BOB);
    join_ok(&mut f.bob, &room, BOB, Some(changed)).await;

    // Clear.
    let result = configure_password(&mut f.admin, &room, "clear", false, None).await;
    assert_eq!(
        result.attr("type"),
        Some("result"),
        "{}",
        String::from(&result)
    );
    let (_, features) = disco_features(&mut f.admin, &room, "disco-cleared").await;
    assert!(
        features.iter().any(|var| var == "muc_unsecured"),
        "{features:?}"
    );
    assert!(
        !features.iter().any(|var| var == "muc_passwordprotected"),
        "{features:?}"
    );
    join_ok(&mut f.carol, &room, CAROL, None).await;
    let reply = owner_form(&mut f.admin, &room, "form-cleared").await;
    assert_eq!(
        form_field(&reply, FIELD_PROTECTED)
            .get_child("value", NS_DATA)
            .map(Element::text)
            .as_deref(),
        Some("0")
    );
}

/// §10.1.3: asking for password protection with no password to enforce is a
/// service policy violation, `<not-acceptable/>`; the room stays unsecured.
#[tokio::test]
async fn protected_room_without_a_password_is_not_acceptable() {
    let (mut f, _guard) = fixture().await;
    let room = unique_room();
    create_room(&mut f.admin, &room).await;

    for (id, secret) in [("no-secret", None), ("blank-secret", Some("   "))] {
        let result = configure_password(&mut f.admin, &room, id, true, secret).await;
        assert_eq!(
            result.attr("type"),
            Some("error"),
            "{}",
            String::from(&result)
        );
        assert!(
            result
                .children()
                .find(|child| child.name() == "error")
                .is_some_and(|error| error
                    .children()
                    .any(|child| child.name() == "not-acceptable" && child.ns() == NS_STANZAS)),
            "{}",
            String::from(&result)
        );
    }
    join_ok(&mut f.bob, &room, BOB, None).await;
}

/// The password is not archived: neither the join presence nor anything the
/// room says afterwards carries it into the room's archive.
#[tokio::test]
async fn archive_never_contains_the_password() {
    let (mut f, _guard) = fixture().await;
    let room = unique_room();
    create_room(&mut f.admin, &room).await;
    configure_password(&mut f.admin, &room, "set-pw", true, Some(SECRET)).await;
    join_ok(&mut f.bob, &room, BOB, Some(SECRET)).await;

    send(
        &mut f.bob,
        Element::builder("message", NS_CLIENT)
            .attr(minidom::rxml::xml_ncname!("type").to_owned(), "groupchat")
            .attr(minidom::rxml::xml_ncname!("to").to_owned(), room.as_str())
            .attr(minidom::rxml::xml_ncname!("id").to_owned(), "hello-1")
            .append(Element::builder("body", NS_CLIENT).append("hello").build())
            .build(),
    )
    .await;
    f.bob
        .recv_matching(|frame| frame.contains("hello-1") && frame.contains("<body"))
        .await
        .expect("room reflects the message");

    send(
        &mut f.admin,
        Element::builder("iq", NS_CLIENT)
            .attr(minidom::rxml::xml_ncname!("type").to_owned(), "set")
            .attr(minidom::rxml::xml_ncname!("id").to_owned(), "mam-1")
            .attr(minidom::rxml::xml_ncname!("to").to_owned(), room.as_str())
            .append(
                Element::builder("query", NS_MAM)
                    .attr(minidom::rxml::xml_ncname!("queryid").to_owned(), "mam-1")
                    .build(),
            )
            .build(),
    )
    .await;
    let mut frames = Vec::new();
    loop {
        let frame = f
            .admin
            .recv_matching(|frame| frame.contains("mam-1") || frame.contains(NS_MAM))
            .await
            .expect("MAM frames");
        let done = frame
            .parse::<Element>()
            .is_ok_and(|element| element.name() == "iq" && element.attr("id") == Some("mam-1"));
        frames.push(frame);
        if done {
            break;
        }
    }
    assert!(
        frames.iter().any(|frame| frame.contains("hello")),
        "the archive holds the room's message: {frames:?}"
    );
    assert!(
        frames.iter().all(|frame| !frame.contains(SECRET)),
        "the archive must not hold the password: {frames:?}"
    );
}

/// Run an admin channels command as `admin` and return the result form.
async fn admin_command(
    admin: &mut WsXmppClient,
    id: &str,
    node: &str,
    fields: &[(&str, &str, &str)],
) -> Element {
    let mut form = Element::builder("x", NS_DATA)
        .attr(minidom::rxml::xml_ncname!("type").to_owned(), "submit")
        .append(field("FORM_TYPE", "hidden", node));
    for (var, field_type, value) in fields {
        form = form.append(field(var, field_type, value));
    }
    send(
        admin,
        Element::builder("iq", NS_CLIENT)
            .attr(minidom::rxml::xml_ncname!("type").to_owned(), "set")
            .attr(minidom::rxml::xml_ncname!("id").to_owned(), id)
            .attr(minidom::rxml::xml_ncname!("to").to_owned(), DOMAIN)
            .append(
                Element::builder("command", NS_COMMANDS)
                    .attr(minidom::rxml::xml_ncname!("node").to_owned(), node)
                    .attr(minidom::rxml::xml_ncname!("action").to_owned(), "execute")
                    .append(form.build())
                    .build(),
            )
            .build(),
    )
    .await;
    let reply = recv_iq(admin, id).await;
    assert_eq!(
        reply.attr("type"),
        Some("result"),
        "{}",
        String::from(&reply)
    );
    reply
}

fn result_value(reply: &Element, var: &str) -> Option<String> {
    reply
        .get_child("command", NS_COMMANDS)
        .and_then(|command| command.get_child("x", NS_DATA))
        .and_then(|form| {
            form.children()
                .find(|child| child.name() == "field" && child.attr("var") == Some(var))
        })
        .and_then(|field| field.get_child("value", NS_DATA))
        .map(Element::text)
}

/// `channels:create` takes an optional `password`; the channel is
/// password-protected from its first join, the result reports
/// `password_protected` (never the password), `channels:update` replaces it
/// and an empty `password` clears it, and `channels:list` reports the state.
#[tokio::test]
async fn admin_channels_commands_set_change_and_clear_the_password() {
    let (mut f, _guard) = fixture().await;
    let created = admin_command(
        &mut f.admin,
        "mk",
        NODE_CHANNELS_CREATE,
        &[
            ("name", "text-single", "vault"),
            ("password", "text-private", SECRET),
        ],
    )
    .await;
    assert_eq!(
        result_value(&created, "password_protected").as_deref(),
        Some("1")
    );
    assert!(
        !String::from(&created).contains(SECRET),
        "{}",
        String::from(&created)
    );
    let channel = result_value(&created, "channel_jid").expect("channel_jid");

    let (_, features) = disco_features(&mut f.bob, &channel, "disco-vault").await;
    assert!(
        features.iter().any(|var| var == "muc_passwordprotected"),
        "{features:?}"
    );
    let denied = join_denied(&mut f.bob, &channel, BOB, None).await;
    assert_not_authorized(&denied, &channel, BOB);
    join_ok(&mut f.bob, &channel, BOB, Some(SECRET)).await;

    let listed = admin_command(&mut f.admin, "ls", NODE_CHANNELS_LIST, &[]).await;
    let listing = String::from(&listed);
    assert!(listing.contains(&channel), "{listing}");
    assert!(!listing.contains(SECRET), "{listing}");
    let protected_cell = listed
        .get_child("command", NS_COMMANDS)
        .and_then(|command| command.get_child("x", NS_DATA))
        .into_iter()
        .flat_map(|form| form.children())
        .filter(|child| child.name() == "item")
        .find(|item| {
            item.children().any(|field| {
                field.attr("var") == Some("channel_jid")
                    && field
                        .get_child("value", NS_DATA)
                        .map(Element::text)
                        .as_deref()
                        == Some(channel.as_str())
            })
        })
        .and_then(|item| {
            item.children()
                .find(|field| field.attr("var") == Some("password_protected"))
                .and_then(|field| field.get_child("value", NS_DATA))
                .map(Element::text)
        });
    assert_eq!(protected_cell.as_deref(), Some("1"), "{listing}");

    // An update that does not mention the password keeps it.
    let kept = admin_command(
        &mut f.admin,
        "rename",
        NODE_CHANNELS_UPDATE,
        &[
            ("channel_jid", "jid-single", &channel),
            ("topic", "text-single", "The vault"),
        ],
    )
    .await;
    assert_eq!(
        result_value(&kept, "password_protected").as_deref(),
        Some("1")
    );
    let denied = join_denied(&mut f.carol, &channel, CAROL, None).await;
    assert_not_authorized(&denied, &channel, CAROL);

    let changed = "second-secret-42";
    admin_command(
        &mut f.admin,
        "change",
        NODE_CHANNELS_UPDATE,
        &[
            ("channel_jid", "jid-single", &channel),
            ("password", "text-private", changed),
        ],
    )
    .await;
    let old = join_denied(&mut f.carol, &channel, CAROL, Some(SECRET)).await;
    assert_not_authorized(&old, &channel, CAROL);
    join_ok(&mut f.carol, &channel, CAROL, Some(changed)).await;

    let cleared = admin_command(
        &mut f.admin,
        "clear",
        NODE_CHANNELS_UPDATE,
        &[
            ("channel_jid", "jid-single", &channel),
            ("password", "text-private", ""),
        ],
    )
    .await;
    assert_eq!(
        result_value(&cleared, "password_protected").as_deref(),
        Some("0")
    );
    let (_, features) = disco_features(&mut f.admin, &channel, "disco-cleared").await;
    assert!(
        features.iter().any(|var| var == "muc_unsecured"),
        "{features:?}"
    );
    join_ok(&mut f.admin, &channel, ADMIN, None).await;
}
