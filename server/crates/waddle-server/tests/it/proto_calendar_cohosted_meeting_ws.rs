//! Attendees of an event whose account is at another tenant of the same
//! server process (#1571, `urn:waddle:meeting:0`), over WebSocket.
//!
//! The server hosts two tenants: `localhost`, whose calendar, rooms and
//! accounts the meeting suite uses, and `second.test`, with accounts of its
//! own. Inviting an account of `second.test` to an event with a dedicated
//! room makes it a member of that room, as inviting a local account does,
//! and reads and writes nothing of `second.test`. The owning tenant's
//! `calls.visitorsEnabled` decides whether such an attendee may be added.

use super::proto_calendar_authorship_ws::{
    admin_command, attribute, command_field, event_id, request_id, retract, ACCOUNTS,
};
use super::proto_calendar_meeting_ws::{
    affiliation, archive_of, body, enter, localpart, meeting_room, meeting_row, now_ms,
    permission_tuples, publish, refused, room_of, say, schedule, store_item, stored, sweep, Draft,
};

use std::time::Duration;

use tokio::sync::Mutex;
use waddle_ws_test_support::iq::round_trip;
use waddle_ws_test_support::stanza::{
    get, is_error, is_result, own_get, own_set, pubsub_items, pubsub_publish, result_payload, set,
    NS_PUBSUB,
};
use waddle_ws_test_support::{sql_params, TestServer, WsXmppClient};
use waddle_xmpp::admin::{
    NS_ADMIN_CHANNELS_CREATE, NS_ADMIN_CHANNELS_KICK, NS_ADMIN_CHANNELS_SET_AFFILIATION,
};
use waddle_xmpp::muc::admin::NS_MUC_ADMIN;
use waddle_xmpp_core::meeting::{is_visitors_disabled_condition, NS_MEETING};
use xmpp_parsers::iq::Iq;
use xmpp_parsers::minidom::Element;
use xmpp_parsers::ns;
use xmpp_parsers::stanza_error::{DefinedCondition, ErrorType};

const NS_BOOKMARKS: &str = "urn:xmpp:bookmarks:1";

const HOST: &str = "localhost";
const OTHER: &str = "second.test";
/// Accounts of `second.test`.
const VISITORS: [(&str, &str); 2] = [("gus", "gus-pw"), ("gil", "gil-pw")];
const GUS: &str = "gus@second.test";
const GIL: &str = "gil@second.test";

static TEST_SERIAL: Mutex<()> = Mutex::const_new(());

/// The two tenants' manifests and databases, which outlive one server.
struct Deployment {
    tenants: tempfile::TempDir,
    data: tempfile::TempDir,
}

impl Deployment {
    /// Two tenants with their accounts. The server seeds accounts in one
    /// tenant at a time, so `second.test` gets its own in a first start.
    fn new() -> Self {
        let deployment = Self {
            tenants: tempfile::tempdir().expect("tenants dir"),
            data: tempfile::tempdir().expect("data dir"),
        };
        deployment.write_manifest(OTHER, serde_json::json!({}));
        deployment.write_manifest(HOST, serde_json::json!({}));
        drop(deployment.run(&VISITORS, &[("WADDLE_TEST_FIXED_ACCOUNT_DOMAIN", OTHER)]));
        deployment
    }

    fn write_manifest(&self, tenant: &str, calls: serde_json::Value) {
        let manifest = serde_json::json!({
            "tenantId": tenant,
            "admins": [format!("admin@{tenant}")],
            "hostnames": [tenant],
            "calls": calls,
        });
        std::fs::write(
            self.tenants.path().join(format!("{tenant}.json")),
            manifest.to_string(),
        )
        .expect("write manifest");
    }

    /// The server, whose tenant `localhost` trusts `homes` to home the hosts
    /// of its rooms.
    fn start_trusting(&self, homes: &[&str]) -> TestServer {
        let manifest = serde_json::json!({
            "tenantId": HOST,
            "admins": [format!("admin@{HOST}")],
            "hostnames": [HOST],
            "federation": { "trustedHomes": homes },
        });
        std::fs::write(
            self.tenants.path().join(format!("{HOST}.json")),
            manifest.to_string(),
        )
        .expect("write manifest");
        self.run(&ACCOUNTS, &[])
    }

    fn run(&self, accounts: &[(&str, &str)], envs: &[(&str, &str)]) -> TestServer {
        let database_url = format!(
            "sqlite://{}?mode=rwc",
            self.data.path().join("waddle.db").display()
        );
        let tenants_dir = self.tenants.path().to_string_lossy().into_owned();
        let mut envs = envs.to_vec();
        envs.push(("WADDLE_TENANTS_DIR", &tenants_dir));
        TestServer::start_persistent_with_extra_envs(&database_url, accounts, &envs)
    }

    /// The server, with `localhost`'s `calls.visitorsEnabled` as given.
    fn start(&self, visitors_enabled: bool) -> TestServer {
        self.write_manifest(
            HOST,
            serde_json::json!({ "visitorsEnabled": visitors_enabled }),
        );
        self.run(&ACCOUNTS, &[])
    }
}

/// `user` of `tenant`, signed in to `server`.
async fn sign_in(server: &TestServer, tenant: &str, user: &str) -> WsXmppClient {
    WsXmppClient::connect_and_auth_with_host(
        &server.ws_url(),
        tenant,
        tenant,
        user,
        &format!("{user}-pw"),
        &format!("{user}-{}", uuid::Uuid::new_v4()),
    )
    .await
    .expect("connect")
}

#[tokio::test]
async fn an_attendee_of_a_co_hosted_tenant_is_a_member_of_the_room() {
    let _guard = TEST_SERIAL.lock().await;
    let deployment = Deployment::new();
    let server = deployment.start(true);
    let mut bob = sign_in(&server, HOST, "bob").await;
    let mut carol = sign_in(&server, HOST, "carol").await;
    let mut gus = sign_in(&server, OTHER, "gus").await;
    let mut gil = sign_in(&server, OTHER, "gil").await;

    let id = event_id();
    let answer = schedule(&mut bob, &id, &[GUS]).await;
    assert!(is_result(&answer), "{answer:?}");
    let room = meeting_room(&mut bob, &id).await;

    // Gus is the first to enter: the room is opened for him as for any
    // member, and he reads and writes in it.
    let entered = enter(&mut gus, &room, GUS).await;
    assert_eq!(affiliation(&entered), Some("member"), "{entered:?}");
    let sent = say(&mut gus, &room, vec![body("hello from next door")]).await;
    assert_ne!(sent.attr("type"), Some("error"), "{sent:?}");
    let entered = enter(&mut bob, &room, "bob").await;
    assert_eq!(affiliation(&entered), Some("owner"));
    let archive = archive_of(&mut gus, &room).await;
    assert!(archive.contains("hello from next door"), "{archive}");

    // Nobody else of either tenant gets in, or learns that the room exists.
    let info = disco_info(&mut gus, &room).await;
    assert!(is_result(&info), "{info:?}");
    for outsider in [&mut gil, &mut carol] {
        let info = disco_info(outsider, &room).await;
        assert!(is_error(&info, DefinedCondition::ItemNotFound), "{info:?}");
    }
    let uninvited = enter(&mut gil, &room, GIL).await;
    assert!(refused(&uninvited), "{uninvited:?}");
    let uninvited = enter(&mut carol, &room, "carol").await;
    assert!(refused(&uninvited), "{uninvited:?}");
}

async fn disco_info(client: &mut WsXmppClient, room: &str) -> Iq {
    let query = Element::builder("query", ns::DISCO_INFO).build();
    round_trip(client, get(&request_id("info"), room, query)).await
}

/// The rooms `client`'s account has bookmarked (XEP-0402).
async fn bookmarks(client: &mut WsXmppClient) -> Vec<String> {
    let answer = round_trip(
        client,
        own_get(&request_id("marks"), pubsub_items(NS_BOOKMARKS)),
    )
    .await;
    result_payload(&answer)
        .and_then(|payload| payload.get_child("items", NS_PUBSUB))
        .map(|items| {
            items
                .children()
                .filter_map(|item| item.attr("id").map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

/// The next message `client` is sent within `budget`.
async fn next_message(client: &mut WsXmppClient, budget: Duration) -> Option<String> {
    client
        .recv_matching_within(budget, |frame| frame.starts_with("<message"))
        .await
        .ok()
}

/// How many notifications wait to be pushed to `account`'s devices, in the
/// databases of the room's tenant and of the other one.
async fn push_candidates(server: &TestServer, account: &str) -> [i64; 2] {
    let sql = "SELECT COUNT(*) FROM notification_candidates WHERE recipient_bare_jid = ?";
    let params = sql_params![account];
    [
        server.sql_query_in(HOST, sql, &params).await[0].get_i64(0),
        server.sql_query_in(OTHER, sql, &params).await[0].get_i64(0),
    ]
}

/// Being listed on an event is not joining its room: until a co-hosted
/// attendee enters, what is said there reaches neither their clients nor
/// their devices, whatever the room's tenant does for its own accounts.
#[tokio::test]
async fn a_co_hosted_member_who_never_joined_is_sent_nothing_from_the_room() {
    let _guard = TEST_SERIAL.lock().await;
    let deployment = Deployment::new();
    let server = deployment.start(true);
    let mut bob = sign_in(&server, HOST, "bob").await;
    let mut carol = sign_in(&server, HOST, "carol").await;
    let mut gus = sign_in(&server, OTHER, "gus").await;
    let block = Element::builder("block", ns::BLOCKING)
        .append(
            Element::builder("item", ns::BLOCKING)
                .attr(attribute("jid"), "bob@localhost")
                .build(),
        )
        .build();
    let answer = round_trip(&mut gus, own_set(&request_id("block"), block)).await;
    assert!(is_result(&answer), "{answer:?}");

    let id = event_id();
    // Gil blocks nobody: what keeps a notification from him is the room.
    let answer = schedule(&mut bob, &id, &["carol@localhost", GUS, GIL]).await;
    assert!(is_result(&answer), "{answer:?}");
    let room = meeting_room(&mut bob, &id).await;
    enter(&mut bob, &room, "bob").await;
    let sent = say(&mut bob, &room, vec![body("buy my thing")]).await;
    assert_ne!(sent.attr("type"), Some("error"), "{sent:?}");

    // The control: a member of the room's own tenant hears of it.
    let heard = carol
        .recv_matching_within(Duration::from_secs(10), |frame| {
            frame.contains("buy my thing")
        })
        .await;
    assert!(heard.is_ok(), "{heard:?}");
    let heard = next_message(&mut gus, Duration::from_secs(2)).await;
    assert_eq!(push_candidates(&server, "carol@localhost").await, [1, 0]);
    assert_eq!(push_candidates(&server, GIL).await, [0, 0]);
    assert_eq!(push_candidates(&server, GUS).await, [0, 0]);
    assert_eq!(heard, None);

    // In the room they read along like anyone else.
    enter(&mut gus, &room, GUS).await;
    say(&mut bob, &room, vec![body("welcome")]).await;
    let heard = gus
        .recv_matching_within(Duration::from_secs(10), |frame| {
            frame.contains("welcome") && frame.contains("groupchat")
        })
        .await;
    assert!(heard.is_ok(), "{heard:?}");
}

/// Bookmarks are in the account's own PEP service, which for an account of
/// another tenant is that tenant's: the room neither writes nor removes one.
#[tokio::test]
async fn nothing_is_written_to_the_other_tenant() {
    let _guard = TEST_SERIAL.lock().await;
    let deployment = Deployment::new();
    let server = deployment.start(true);
    let mut bob = sign_in(&server, HOST, "bob").await;
    let mut carol = sign_in(&server, HOST, "carol").await;
    let mut gus = sign_in(&server, OTHER, "gus").await;

    let id = event_id();
    let answer = schedule(&mut bob, &id, &["carol@localhost", GUS]).await;
    assert!(is_result(&answer), "{answer:?}");
    let room = meeting_room(&mut bob, &id).await;
    assert_eq!(bookmarks(&mut carol).await, [room.as_str()]);
    assert_eq!(bookmarks(&mut gus).await, Vec::<String>::new());

    // Gus bookmarks the room himself, and it is his to keep.
    let conference = Element::builder("conference", NS_BOOKMARKS)
        .attr(attribute("autojoin"), "true")
        .build();
    let marked = own_set(
        &request_id("mark"),
        pubsub_publish(NS_BOOKMARKS, &room, conference),
    );
    let answer = round_trip(&mut gus, marked).await;
    assert!(is_result(&answer), "{answer:?}");

    let answer = retract(&mut bob, &id).await;
    assert!(is_result(&answer), "{answer:?}");
    assert!(meeting_row(&server, &room).await.is_none());
    assert_eq!(permission_tuples(&server, &room).await, 0);
    assert_eq!(bookmarks(&mut carol).await, Vec::<String>::new());
    assert_eq!(bookmarks(&mut gus).await, [room.as_str()]);
    let gone = enter(&mut gus, &room, GUS).await;
    assert!(refused(&gone), "{gone:?}");
}

/// Asks, as the room's owner, for `account` to have the affiliation `to`.
async fn ask_affiliation(owner: &mut WsXmppClient, room: &str, account: &str, to: &str) -> Iq {
    let query = Element::builder("query", NS_MUC_ADMIN)
        .append(
            Element::builder("item", NS_MUC_ADMIN)
                .attr(attribute("jid"), account)
                .attr(attribute("affiliation"), to)
                .build(),
        )
        .build();
    round_trip(owner, set(&request_id("aff"), room, query)).await
}

/// Sets `account`'s affiliation in `room`, as its owner does.
async fn set_affiliation(owner: &mut WsXmppClient, room: &str, account: &str, to: &str) {
    let answer = ask_affiliation(owner, room, account, to).await;
    assert!(is_result(&answer), "{answer:?}");
}

/// A meeting as [`schedule`] publishes it, with a title of its own.
fn titled<'a>(summary: &'a str, attendees: &'a [&'a str]) -> Draft<'a> {
    Draft {
        summary,
        attendees,
        dedicated: true,
        room: None,
    }
}

/// Someone the room's owner removed or banned is not put back by an edit of
/// the event, which invites only who it adds.
#[tokio::test]
async fn a_removed_attendee_is_not_put_back() {
    let _guard = TEST_SERIAL.lock().await;
    let deployment = Deployment::new();
    let server = deployment.start(true);
    let mut bob = sign_in(&server, HOST, "bob").await;
    let mut gus = sign_in(&server, OTHER, "gus").await;
    let mut gil = sign_in(&server, OTHER, "gil").await;

    let id = event_id();
    assert!(is_result(&schedule(&mut bob, &id, &[GUS]).await));
    let room = meeting_room(&mut bob, &id).await;
    enter(&mut bob, &room, "bob").await;
    set_affiliation(&mut bob, &room, GUS, "none").await;
    set_affiliation(&mut bob, &room, GIL, "outcast").await;

    let edit = publish(&mut bob, &id, &titled("Moved", &[GUS, GIL])).await;
    assert!(is_result(&edit), "{edit:?}");
    for (client, nick) in [(&mut gus, GUS), (&mut gil, GIL)] {
        let presence = enter(client, &room, nick).await;
        assert!(refused(&presence), "{nick}: {presence:?}");
    }
}

/// A provisioning that stopped after the room's row was written is finished
/// by the sweep of the server that starts next, for a co-hosted attendee as
/// for a local one.
#[tokio::test]
async fn the_sweep_after_a_restart_finishes_the_invitations() {
    let _guard = TEST_SERIAL.lock().await;
    let deployment = Deployment::new();
    let attendees = ["carol@localhost", GUS, "eve@elsewhere.example"];
    let id = event_id();
    let room = {
        let server = deployment.start(true);
        let mut bob = sign_in(&server, HOST, "bob").await;
        assert!(is_result(&schedule(&mut bob, &id, &attendees).await));
        let room = meeting_room(&mut bob, &id).await;
        // The organiser, Carol and Gus: nobody at a server this one does
        // not run.
        assert_eq!(permission_tuples(&server, &room).await, 3);
        server
            .sql_execute(
                "DELETE FROM permission_tuples WHERE object_id = ?",
                &sql_params![localpart(&room)],
            )
            .await;
        let unstamped = titled("Planning", &attendees);
        store_item(&server, &id, Some("bob@localhost"), &unstamped).await;
        room
    };

    let server = deployment.start(true);
    let report = sweep(&server, now_ms()).await;
    assert_eq!(report.provisioned, 1, "{report:?}");
    let mut bob = sign_in(&server, HOST, "bob").await;
    assert_eq!(meeting_room(&mut bob, &id).await, room);
    assert_eq!(permission_tuples(&server, &room).await, 3);
    let mut gus = sign_in(&server, OTHER, "gus").await;
    let entered = enter(&mut gus, &room, GUS).await;
    assert_eq!(affiliation(&entered), Some("member"), "{entered:?}");
}

/// Whether a publish was refused because the tenant lets no visitors in.
fn refused_for_visitors(answer: &Iq) -> bool {
    match answer {
        Iq::Error { error, .. } => {
            error.defined_condition == DefinedCondition::NotAcceptable
                && error.type_ == ErrorType::Modify
                && error
                    .other
                    .as_ref()
                    .is_some_and(is_visitors_disabled_condition)
        }
        _ => false,
    }
}

#[tokio::test]
async fn without_visitors_a_co_hosted_attendee_cannot_be_added() {
    let _guard = TEST_SERIAL.lock().await;
    let deployment = Deployment::new();
    let server = deployment.start(false);
    let mut bob = sign_in(&server, HOST, "bob").await;

    // The organiser is told, and nothing is stored. The answer is the same
    // whether the account exists or not.
    for account in [GUS, "nobody@second.test"] {
        let id = event_id();
        let answer = schedule(&mut bob, &id, &["carol@localhost", account]).await;
        assert!(refused_for_visitors(&answer), "{account}: {answer:?}");
        assert!(stored(&mut bob, &id).await.is_none());
    }

    // An event without a room of its own invites whom it likes; asking for
    // the room is what would let them in.
    let id = event_id();
    let plain = Draft {
        dedicated: false,
        ..titled("Open house", &[GUS])
    };
    let answer = publish(&mut bob, &id, &plain).await;
    assert!(is_result(&answer), "{answer:?}");
    let answer = schedule(&mut bob, &id, &[GUS]).await;
    assert!(refused_for_visitors(&answer), "{answer:?}");
    let event = stored(&mut bob, &id).await.expect("the event as it was");
    assert_eq!(room_of(&event), None);

    // Someone at a server this one does not run is not its concern.
    let id = event_id();
    let answer = schedule(&mut bob, &id, &["eve@elsewhere.example"]).await;
    assert!(is_result(&answer), "{answer:?}");
}

/// Turning the switch off takes the room from nobody who was invited before.
#[tokio::test]
async fn turning_visitors_off_removes_nobody() {
    let _guard = TEST_SERIAL.lock().await;
    let deployment = Deployment::new();
    let id = event_id();
    {
        let server = deployment.start(true);
        let mut bob = sign_in(&server, HOST, "bob").await;
        assert!(is_result(&schedule(&mut bob, &id, &[GUS]).await));
    }
    let server = deployment.start(false);
    let mut bob = sign_in(&server, HOST, "bob").await;
    let mut gus = sign_in(&server, OTHER, "gus").await;
    let room = meeting_room(&mut bob, &id).await;

    let answer = publish(&mut bob, &id, &titled("Moved", &[GUS, GIL])).await;
    assert!(refused_for_visitors(&answer), "{answer:?}");
    let event = String::from(&stored(&mut bob, &id).await.expect("stored"));
    assert!(
        event.contains("Planning") && !event.contains(GIL),
        "{event}"
    );

    // Every edit that adds no such attendee goes through.
    for attendees in [&[GUS, "dave@localhost"][..], &["dave@localhost"][..]] {
        let answer = publish(&mut bob, &id, &titled("Moved", attendees)).await;
        assert!(is_result(&answer), "{answer:?}");
        assert_eq!(meeting_room(&mut bob, &id).await, room);
    }
    let entered = enter(&mut gus, &room, GUS).await;
    assert_eq!(affiliation(&entered), Some("member"), "{entered:?}");

    // Taken off the list, Gus would be a new attendee again.
    let answer = publish(&mut bob, &id, &titled("Moved", &[GUS])).await;
    assert!(refused_for_visitors(&answer), "{answer:?}");
}

/// The sweep holds to the switch too: an attendee who was not a member when
/// it was turned off is not admitted, and the event counts as finished.
#[tokio::test]
async fn the_sweep_admits_no_visitor_while_they_are_off() {
    let _guard = TEST_SERIAL.lock().await;
    let deployment = Deployment::new();
    let server = deployment.start(false);
    let mut bob = sign_in(&server, HOST, "bob").await;
    let mut gus = sign_in(&server, OTHER, "gus").await;
    let id = event_id();
    assert!(is_result(
        &schedule(&mut bob, &id, &["carol@localhost"]).await
    ));
    let room = meeting_room(&mut bob, &id).await;
    let unstamped = titled("Planning", &["carol@localhost", GUS]);
    store_item(&server, &id, Some("bob@localhost"), &unstamped).await;

    let report = sweep(&server, now_ms()).await;
    assert_eq!(report.provisioned, 1, "{report:?}");
    assert_eq!(meeting_room(&mut bob, &id).await, room);
    let presence = enter(&mut gus, &room, GUS).await;
    assert!(refused(&presence), "{presence:?}");
}

/// The switch holds for the room's owners and the community's admins too:
/// what the calendar refuses they cannot do by hand. Taking a standing away,
/// and banning, always work.
#[tokio::test]
async fn without_visitors_nobody_lets_a_co_hosted_account_into_the_room() {
    let _guard = TEST_SERIAL.lock().await;
    let deployment = Deployment::new();
    let id = event_id();
    {
        let server = deployment.start(true);
        let mut bob = sign_in(&server, HOST, "bob").await;
        assert!(is_result(&schedule(&mut bob, &id, &[GUS]).await));
    }
    let server = deployment.start(false);
    let mut bob = sign_in(&server, HOST, "bob").await;
    let mut gus = sign_in(&server, OTHER, "gus").await;
    let mut gil = sign_in(&server, OTHER, "gil").await;
    let mut admin = WsXmppClient::connect_and_auth_with_host(
        &server.ws_url(),
        HOST,
        HOST,
        "admin",
        server.fixed_account_password(),
        &format!("admin-{}", uuid::Uuid::new_v4()),
    )
    .await
    .expect("connect");
    let room = meeting_room(&mut bob, &id).await;
    enter(&mut bob, &room, "bob").await;

    let answer = ask_affiliation(&mut bob, &room, GIL, "member").await;
    assert!(refused_for_visitors(&answer), "{answer:?}");
    // An affiliation is given to an address, never to a nickname.
    let by_nick = Element::builder("query", NS_MUC_ADMIN)
        .append(
            Element::builder("item", NS_MUC_ADMIN)
                .attr(attribute("nick"), GIL)
                .attr(attribute("affiliation"), "member")
                .build(),
        )
        .build();
    let answer = round_trip(&mut bob, set(&request_id("nick"), &room, by_nick)).await;
    assert!(
        is_error(&answer, DefinedCondition::BadRequest),
        "{answer:?}"
    );
    // The admin console follows the same setting.
    let answer = admin_command(
        &mut admin,
        "urn:waddle:admin:channels:set-affiliation:0",
        &[
            ("channel_jid", &room),
            ("member_jid", GIL),
            ("affiliation", "member"),
        ],
    )
    .await;
    assert!(
        is_error(&answer, DefinedCondition::NotAllowed),
        "{answer:?}"
    );
    let presence = enter(&mut gil, &room, GIL).await;
    assert!(refused(&presence), "{presence:?}");

    // Banning and lifting the ban; and an account of the tenant itself.
    set_affiliation(&mut bob, &room, GIL, "outcast").await;
    let answer = ask_affiliation(&mut bob, &room, GIL, "member").await;
    assert!(refused_for_visitors(&answer), "{answer:?}");
    set_affiliation(&mut bob, &room, GIL, "none").await;
    set_affiliation(&mut bob, &room, "dave@localhost", "member").await;

    // Gus was invited before and keeps that standing, until it is taken.
    set_affiliation(&mut bob, &room, GUS, "member").await;
    let entered = enter(&mut gus, &room, GUS).await;
    assert_eq!(affiliation(&entered), Some("member"), "{entered:?}");
    set_affiliation(&mut bob, &room, GUS, "none").await;
    let answer = ask_affiliation(&mut bob, &room, GUS, "member").await;
    assert!(refused_for_visitors(&answer), "{answer:?}");
}

/// Whether a publish was refused because it lists too many co-hosted
/// attendees.
fn refused_for_too_many(answer: &Iq) -> bool {
    matches!(answer, Iq::Error { error, .. }
        if error.defined_condition == DefinedCondition::NotAcceptable
            && error.type_ == ErrorType::Modify
            && error.other.as_ref().is_some_and(|other| other.is("too-many-visitors", NS_MEETING)))
}

#[tokio::test]
async fn an_event_invites_at_most_thirty_two_co_hosted_attendees() {
    let _guard = TEST_SERIAL.lock().await;
    let deployment = Deployment::new();
    let server = deployment.start(true);
    let mut bob = sign_in(&server, HOST, "bob").await;
    let addresses: Vec<String> = (0..33).map(|n| format!("guest-{n}@{OTHER}")).collect();
    let all: Vec<&str> = addresses.iter().map(String::as_str).collect();

    let id = event_id();
    let answer = schedule(&mut bob, &id, &all).await;
    assert!(refused_for_too_many(&answer), "{answer:?}");
    assert!(stored(&mut bob, &id).await.is_none());

    // People of the tenant, and of servers this one does not run, are not
    // counted.
    let mut listed = all[..32].to_vec();
    listed.extend(["carol@localhost", "eve@elsewhere.example"]);
    let answer = schedule(&mut bob, &id, &listed).await;
    assert!(is_result(&answer), "{answer:?}");
    let room = meeting_room(&mut bob, &id).await;
    assert_eq!(permission_tuples(&server, &room).await, 34);
    listed.push(all[32]);
    let answer = schedule(&mut bob, &id, &listed).await;
    assert!(refused_for_too_many(&answer), "{answer:?}");

    // An event that lists more already can still be edited, and shortened.
    store_item(
        &server,
        &id,
        Some("bob@localhost"),
        &titled("Planning", &all),
    )
    .await;
    let answer = publish(&mut bob, &id, &titled("Moved", &all)).await;
    assert!(is_result(&answer), "{answer:?}");
}

/// The feature a tenant's own accounts read from their server before they
/// offer to invite someone by address.
const VISITORS_FEATURE: &str = "urn:waddle:meeting:0#visitors";

fn offers_visitors(info: &Iq) -> bool {
    result_payload(info).is_some_and(|query| {
        query
            .children()
            .any(|child| child.name() == "feature" && child.attr("var") == Some(VISITORS_FEATURE))
    })
}

#[tokio::test]
async fn the_server_tells_its_own_accounts_whether_they_can_invite_visitors() {
    let _guard = TEST_SERIAL.lock().await;
    let deployment = Deployment::new();
    {
        let server = deployment.start(true);
        let mut bob = sign_in(&server, HOST, "bob").await;
        let mut gus = sign_in(&server, OTHER, "gus").await;
        assert!(offers_visitors(&disco_info(&mut bob, HOST).await));
        // Another tenant's accounts are told nothing about this one.
        let info = disco_info(&mut gus, HOST).await;
        assert!(!offers_visitors(&info), "{info:?}");
    }
    let server = deployment.start(false);
    let mut bob = sign_in(&server, HOST, "bob").await;
    let info = disco_info(&mut bob, HOST).await;
    assert!(is_result(&info), "{info:?}");
    assert!(!offers_visitors(&info), "{info:?}");
}

/// Sign in the administrator of `localhost`.
async fn administrator(server: &TestServer) -> WsXmppClient {
    WsXmppClient::connect_and_auth_with_host(
        &server.ws_url(),
        HOST,
        HOST,
        "admin",
        server.fixed_account_password(),
        &format!("admin-{}", uuid::Uuid::new_v4()),
    )
    .await
    .expect("connect")
}

async fn bound_standings(server: &TestServer) -> Vec<(String, String)> {
    server
        .sql_query_in(
            HOST,
            "SELECT account, standing FROM visitor_standings",
            &sql_params![],
        )
        .await
        .iter()
        .map(|row| (row.get_str(0).to_owned(), row.get_str(1).to_owned()))
        .collect()
}

/// An owner of another tenant's room, granted in the admin console: the
/// home must be trusted, and the grant is bound to it (#3349).
#[tokio::test]
async fn the_admin_console_makes_a_co_hosted_account_the_host_of_a_room() {
    let _guard = TEST_SERIAL.lock().await;
    let deployment = Deployment::new();
    let room = {
        let server = deployment.start_trusting(&[]);
        let mut admin = administrator(&server).await;
        let created =
            admin_command(&mut admin, NS_ADMIN_CHANNELS_CREATE, &[("name", "Hosted")]).await;
        let room = command_field(&created, "channel_jid").expect("a new room");
        let as_owner = [
            ("channel_jid", room.as_str()),
            ("member_jid", GUS),
            ("affiliation", "owner"),
        ];
        let refused = admin_command(&mut admin, NS_ADMIN_CHANNELS_SET_AFFILIATION, &as_owner).await;
        let Iq::Error { error, .. } = &refused else {
            panic!("the home is not listed: {refused:?}");
        };
        assert_eq!(error.defined_condition, DefinedCondition::NotAllowed);
        assert!(
            error
                .texts
                .values()
                .any(|text| text.contains("federation.trustedHomes")),
            "{error:?}"
        );
        assert!(bound_standings(&server).await.is_empty());
        room
    };
    let as_owner = [
        ("channel_jid", room.as_str()),
        ("member_jid", GUS),
        ("affiliation", "owner"),
    ];

    let server = deployment.start_trusting(&[OTHER]);
    let mut admin = administrator(&server).await;
    let granted = admin_command(&mut admin, NS_ADMIN_CHANNELS_SET_AFFILIATION, &as_owner).await;
    assert!(is_result(&granted), "{granted:?}");
    assert_eq!(
        bound_standings(&server).await,
        vec![(GUS.to_owned(), "owner".to_owned())]
    );
    let mut gus = sign_in(&server, OTHER, "gus").await;
    let entered = enter(&mut gus, &room, GUS).await;
    assert_eq!(affiliation(&entered), Some("owner"), "{entered:?}");
    // Owning a room makes nobody an administrator of the tenant.
    let refused = admin_command(&mut gus, NS_ADMIN_CHANNELS_SET_AFFILIATION, &as_owner).await;
    assert!(matches!(refused, Iq::Error { .. }), "{refused:?}");

    let as_member = [
        ("channel_jid", room.as_str()),
        ("member_jid", GUS),
        ("affiliation", "member"),
    ];
    let lowered = admin_command(&mut admin, NS_ADMIN_CHANNELS_SET_AFFILIATION, &as_member).await;
    assert!(is_result(&lowered), "{lowered:?}");
    assert!(bound_standings(&server).await.is_empty());
    let kick = [("channel_jid", room.as_str()), ("occupant_jid", GUS)];
    let kicked = admin_command(&mut admin, NS_ADMIN_CHANNELS_KICK, &kick).await;
    assert!(is_result(&kicked), "{kicked:?}");
}
