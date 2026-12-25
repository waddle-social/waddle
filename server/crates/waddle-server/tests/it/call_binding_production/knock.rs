//! Waiting-room requests across the co-hosted WebSocket boundary.

use std::time::Duration;

use chrono::DateTime;
use minidom::Element;
use waddle_server::call_binding::BindingEndReason;
use waddle_server::test_support::call_fixture_room_registry;
use waddle_server::time::now_ms;
use waddle_ws_test_support::iq::round_trip;
use waddle_ws_test_support::WsXmppClient;
use waddle_xmpp::admin::{NS_CALL_LOCK, NS_CALL_UNLOCK};
use waddle_xmpp::disco::DISCO_INFO_NS;
use waddle_xmpp::muc::admin::{build_admin_items_query, AdminItem};
use waddle_xmpp::muc::room_actor::GetSnapshot;
use waddle_xmpp::muc::room_registry_actor::GetRoom;
use waddle_xmpp::xep::xep_waddle_call_admission::NS_CALL_ADMISSION as NS;
use waddle_xmpp::Affiliation;
use xmpp_parsers::iq::Iq;

use crate::co_hosted_tenant_federation::Client;
use crate::xep0050_call_mute_all_ws::{members_only_form, set_lock};

use super::host_mute::completion_note;
use super::host_mute::waiting_room::{offer, submit};
use super::participant_notices::{full_jid, join_call, join_call_response, room, set_room_level};
use super::visitor_room_calls::{condition, hang_up, owner, Visit, HOME, ROOM};
use super::waiting_room_gate::assert_held;

const BOB: &str = "bob@other.example";

pub(super) async fn live() -> (Visit, Client) {
    let visit = Visit::start(&owner(true, true)).await;
    let mut host = Client(visit.fixture.creator().await);
    join_call(&mut host.0, "host").await;
    (visit, host)
}

pub(super) async fn phone(visit: &Visit) -> Client {
    let mut client = visit.fixture.authenticated_at(HOME, "bob").await;
    client.bind("phone").await.expect("second device binds");
    Client(client)
}

pub(super) async fn ask(client: &mut Client, type_: &str, name: &str) -> Element {
    client
        .iq(type_, ROOM, name, Element::builder(name, NS).build())
        .await
}

pub(super) fn status(answer: &Element, expected: &str) -> Option<String> {
    assert_eq!(answer.attr("type"), Some("result"), "{answer:?}");
    assert_eq!(answer.attr("from"), Some(ROOM), "{answer:?}");
    let payload = answer.get_child("knock", NS).expect("knock reply");
    assert_eq!(payload.attr("status"), Some(expected), "{answer:?}");
    let expires = payload.attr("expires").map(str::to_owned);
    assert_eq!(expires.is_some(), expected == "waiting", "{answer:?}");
    expires
}

fn error(reply: &Element, expected: &str, type_: &str) -> Option<String> {
    assert_eq!(reply.attr("type"), Some("error"), "{reply:?}");
    assert_eq!(condition(reply), Some(expected), "{reply:?}");
    let error = reply
        .children()
        .find(|child| child.name() == "error")
        .expect("error");
    assert_eq!(error.attr("type"), Some(type_), "{reply:?}");
    error
        .get_child("text", "urn:ietf:params:xml:ns:xmpp-stanzas")
        .map(Element::text)
}

fn empty(reply: &Element) {
    assert_eq!(reply.attr("type"), Some("result"), "{reply:?}");
    assert_eq!(reply.children().count(), 0, "{reply:?}");
}

async fn count_rows(visit: &Visit, account: &str) -> i64 {
    let mut rows = visit
        .fixture
        .database
        .guard()
        .await
        .expect("database")
        .query(
            "SELECT count(*) FROM call_waiting_room WHERE account = ?",
            waddle_server::db_params![account],
        )
        .await
        .expect("waiting room");
    rows.next_row().expect("count row").get(0).expect("count")
}

async fn stored(visit: &Visit) -> (String, Option<String>) {
    let mut rows = visit
        .fixture
        .database
        .guard()
        .await
        .expect("database")
        .query(
            "SELECT state, waiting_device FROM call_waiting_room WHERE account = ?",
            waddle_server::db_params![BOB],
        )
        .await
        .expect("waiting room");
    let row = rows.next_row().expect("bob's wait");
    (row.get(0).expect("state"), row.get(1).expect("device"))
}

async fn seated(visit: &Visit, client: &WsXmppClient) -> bool {
    let actor = call_fixture_room_registry(&visit.fixture.state, &room())
        .ask(GetRoom { room_jid: room() })
        .await
        .expect("room lookup")
        .expect("live room");
    let snapshot = actor.ask(GetSnapshot).await.expect("room snapshot");
    snapshot
        .room
        .session_generation(&full_jid(client))
        .is_some()
}

#[tokio::test]
async fn outsider_knock_opens_a_wait() {
    let (visit, _host) = live().await;
    let mut visitor = visit.visitor("bob").await;
    assert!(!seated(&visit, &visitor.0).await);
    let before = now_ms();
    let reply = ask(&mut visitor, "set", "knock").await;
    let expiry = status(&reply, "waiting").expect("waiting expiry");
    let expiry_ms = DateTime::parse_from_rfc3339(&expiry)
        .expect("RFC 3339 expiry")
        .timestamp_millis();
    assert!(
        (before + 299_000..=now_ms() + 300_000).contains(&expiry_ms),
        "{expiry}"
    );
    assert!(!seated(&visit, &visitor.0).await);
    assert!(!visit.in_call(&full_jid(&visitor.0)));
}

#[tokio::test]
async fn read_with_no_wait_returns_none() {
    let (visit, _host) = live().await;
    let mut visitor = visit.visitor("bob").await;
    status(&ask(&mut visitor, "get", "knock").await, "none");
    assert_eq!(count_rows(&visit, BOB).await, 0);
}

#[tokio::test]
async fn repeat_knocks_move_the_device_and_keep_the_expiry() {
    let (visit, _host) = live().await;
    let mut bob = visit.visitor("bob").await;
    let mut other = phone(&visit).await;
    let expiry = status(&ask(&mut bob, "set", "knock").await, "waiting");
    assert_eq!(
        status(&ask(&mut bob, "set", "knock").await, "waiting"),
        expiry
    );
    assert_eq!(
        stored(&visit).await,
        (
            "waiting".to_owned(),
            Some("bob@other.example/web".to_owned())
        )
    );
    assert_eq!(
        status(&ask(&mut other, "get", "knock").await, "waiting"),
        expiry
    );
    assert_eq!(
        stored(&visit).await.1.as_deref(),
        Some("bob@other.example/web")
    );
    assert_eq!(
        status(&ask(&mut other, "set", "knock").await, "waiting"),
        expiry
    );
    assert_eq!(
        stored(&visit).await,
        (
            "waiting".to_owned(),
            Some("bob@other.example/phone".to_owned())
        )
    );
    assert_eq!(count_rows(&visit, BOB).await, 1);
    assert!(!seated(&visit, &other.0).await);

    empty(&ask(&mut bob, "set", "withdraw").await);
    empty(&ask(&mut bob, "set", "withdraw").await);
    status(&ask(&mut other, "get", "knock").await, "none");
    let mut audit = visit
        .fixture
        .database
        .guard()
        .await
        .expect("database")
        .query(
            "SELECT event_type, count(*) FROM audit_records
             WHERE kind='call' AND room_jid=? AND event_type IN ('knock', 'knock_withdrawn')
             GROUP BY event_type ORDER BY event_type",
            waddle_server::db_params![ROOM],
        )
        .await
        .expect("query the owning tenant's audit trail");
    for event in ["knock", "knock_withdrawn"] {
        let row = audit.next_row().expect("audit event");
        assert_eq!(row.get::<String>(0).expect("event type"), event);
        assert_eq!(row.get::<i64>(1).expect("event count"), 1);
    }
    assert!(audit.next_row().is_none());
}

#[tokio::test]
async fn withdrawing_and_reading_still_work_while_locked() {
    let (visit, mut host) = live().await;
    let mut bob = visit.visitor("bob").await;
    let expiry = status(&ask(&mut bob, "set", "knock").await, "waiting");
    completion_note(set_lock(&mut host.0, NS_CALL_LOCK).await);
    let refusal = ask(&mut bob, "set", "knock").await;
    assert_eq!(
        error(&refusal, "forbidden", "auth").as_deref(),
        Some("A moderator locked this call. You can join when it is unlocked.")
    );
    assert_eq!(
        status(&ask(&mut bob, "get", "knock").await, "waiting"),
        expiry
    );
    empty(&ask(&mut bob, "set", "withdraw").await);
    status(&ask(&mut bob, "get", "knock").await, "none");
    completion_note(set_lock(&mut host.0, NS_CALL_UNLOCK).await);
    status(&ask(&mut bob, "set", "knock").await, "waiting");
}

#[tokio::test]
async fn a_knock_at_off_closes_the_wait_without_granting_admission() {
    let (visit, mut host) = live().await;
    let mut bob = visit.visitor("bob").await;
    bob.join(ROOM, "bob").await;
    status(&ask(&mut bob, "set", "knock").await, "waiting");
    set_room_level(&mut host.0, &room(), "off").await;

    status(&ask(&mut bob, "get", "knock").await, "admitted");
    assert_eq!(stored(&visit).await.0, "waiting", "a read changes nothing");
    status(&ask(&mut bob, "set", "knock").await, "admitted");
    status(&ask(&mut bob, "get", "knock").await, "admitted");
    assert_eq!(stored(&visit).await, ("withdrawn".to_owned(), None));

    let form = offer(&mut host.0).await;
    completion_note(submit(&mut host.0, form, "everyone").await);
    status(&ask(&mut bob, "get", "knock").await, "none");
    assert_held(&join_call_response(&mut bob.0, "raised").await, true);
}

#[tokio::test]
async fn passing_the_gate_on_another_device_admits_the_waiting_account() {
    let (visit, mut host) = live().await;
    let mut bob = visit.visitor("bob").await;
    let mut other = phone(&visit).await;
    status(&ask(&mut bob, "set", "knock").await, "waiting");
    set_room_level(&mut host.0, &room(), "off").await;
    other.join(ROOM, "bob").await;
    join_call(&mut other.0, "other-device").await;
    assert_eq!(stored(&visit).await, ("admitted".to_owned(), None));

    let form = offer(&mut host.0).await;
    completion_note(submit(&mut host.0, form, "everyone").await);
    status(&ask(&mut bob, "get", "knock").await, "admitted");
}

#[tokio::test]
async fn concurrent_knocks_open_only_one_wait() {
    let (visit, _host) = live().await;
    let mut bob = visit.visitor("bob").await;
    let mut other = phone(&visit).await;
    let (first, second) = tokio::join!(
        ask(&mut bob, "set", "knock"),
        ask(&mut other, "set", "knock")
    );
    assert_eq!(status(&first, "waiting"), status(&second, "waiting"));
    assert_eq!(count_rows(&visit, BOB).await, 1);
}

#[tokio::test]
async fn accounts_the_level_does_not_hold_create_no_row() {
    let (visit, mut host) = live().await;
    let mut local = Client(visit.fixture.client("local").await);
    for client in [&mut host, &mut local] {
        status(&ask(client, "set", "knock").await, "admitted");
        status(&ask(client, "get", "knock").await, "admitted");
    }
    assert_eq!(count_rows(&visit, "local@example.com").await, 0);
    assert_eq!(
        count_rows(&visit, "alice@example.com").await,
        1,
        "the host already has an admission from starting the call"
    );
}

pub(super) async fn set_affiliation(host: &mut Client, account: &str, affiliation: Affiliation) {
    let answer = round_trip(
        &mut host.0,
        Iq::Set {
            from: None,
            to: Some(room().into()),
            id: "set-affiliation".to_owned(),
            payload: build_admin_items_query(&[AdminItem {
                jid: Some(account.parse().expect("account")),
                nick: None,
                affiliation: Some(affiliation),
                role: None,
                reason: None,
            }]),
        },
    )
    .await;
    assert!(matches!(answer, Iq::Result { .. }), "{answer:?}");
}

#[tokio::test]
async fn a_moderator_can_knock_without_creating_a_row_even_at_everyone() {
    let (visit, mut host) = live().await;
    let mut admin = Client(visit.fixture.client("admin").await);
    set_affiliation(&mut host, "admin@example.com", Affiliation::Admin).await;
    set_room_level(&mut host.0, &room(), "everyone").await;
    status(&ask(&mut admin, "set", "knock").await, "admitted");
    assert_eq!(count_rows(&visit, "admin@example.com").await, 0);
}

#[tokio::test]
async fn a_lasting_role_counts_before_its_holder_enters_the_room() {
    let (visit, mut host) = live().await;
    set_affiliation(&mut host, BOB, Affiliation::Member).await;
    let mut bob = visit.visitor("bob").await;
    status(&ask(&mut bob, "set", "knock").await, "admitted");
    status(&ask(&mut bob, "get", "knock").await, "admitted");
    assert!(!seated(&visit, &bob.0).await);
    assert_eq!(count_rows(&visit, BOB).await, 0);
}

async fn set_members_only(host: &mut Client) {
    empty(
        &host
            .iq("set", ROOM, "members-only", members_only_form())
            .await,
    );
}

async fn blocked_join_matches_requests(client: &mut Client, expected: &str) {
    let join = client.join(ROOM, "bob").await;
    let reason = error(&join, expected, "auth").expect("join refuses with text");
    for (type_, name) in [("set", "knock"), ("get", "knock"), ("set", "withdraw")] {
        let answer = ask(client, type_, name).await;
        assert_eq!(
            error(&answer, expected, "auth").as_deref(),
            Some(reason.as_str())
        );
    }
}

#[tokio::test]
async fn room_entry_errors_do_not_disclose_a_call() {
    for has_call in [false, true] {
        let visit = Visit::start(&owner(true, true)).await;
        let mut host = Client(visit.fixture.creator().await);
        if has_call {
            join_call(&mut host.0, "host").await;
        }
        let mut banned = visit.visitor("bob").await;
        set_affiliation(&mut host, BOB, Affiliation::Outcast).await;
        blocked_join_matches_requests(&mut banned, "forbidden").await;
        set_members_only(&mut host).await;
        let mut outsider = visit.visitor("outsider").await;
        blocked_join_matches_requests(&mut outsider, "registration-required").await;
        assert_eq!(count_rows(&visit, BOB).await, 0);
        assert_eq!(count_rows(&visit, "outsider@other.example").await, 0);
    }
}

#[tokio::test]
async fn a_void_standing_is_refused_before_call_admission() {
    use waddle_server::test_support::store_room_standing;

    let (visit, _host) = live().await;
    let mut visitor = visit.visitor("bob").await;
    store_room_standing(
        &visit.fixture.state,
        &room(),
        &BOB.parse().expect("visitor account"),
        Affiliation::Admin,
    )
    .await;
    blocked_join_matches_requests(&mut visitor, "forbidden").await;
    assert_eq!(count_rows(&visit, BOB).await, 0);
}

#[tokio::test]
async fn a_protected_room_only_accepts_knocks_from_a_seated_device() {
    use waddle_xmpp::xep::xep0004::{DataForm, Field, FieldType, FormType, ToElement};

    let (visit, mut host) = live().await;
    let mut bob = visit.visitor("bob").await;
    bob.join(ROOM, "bob").await;
    assert!(seated(&visit, &bob.0).await);
    let payload = Element::builder("query", "http://jabber.org/protocol/muc#owner")
        .append(
            DataForm::new(FormType::Submit)
                .add_field(Field::form_type(
                    "http://jabber.org/protocol/muc#roomconfig",
                ))
                .add_field(Field::boolean("muc#roomconfig_passwordprotectedroom", true))
                .add_field(
                    Field::new("muc#roomconfig_roomsecret", FieldType::TextPrivate)
                        .with_value("room-password"),
                )
                .to_element(),
        )
        .build();
    empty(&host.iq("set", ROOM, "protect", payload).await);
    let mut other = phone(&visit).await;
    blocked_join_matches_requests(&mut other, "not-authorized").await;
    assert_eq!(count_rows(&visit, BOB).await, 0);
    status(&ask(&mut bob, "set", "knock").await, "waiting");
}

#[tokio::test]
async fn visitors_off_refuses_every_admission_request_with_or_without_a_call() {
    for has_call in [false, true] {
        let visit = Visit::start(&owner(true, true)).await;
        let mut host = visit.fixture.creator().await;
        if has_call {
            join_call(&mut host, "host").await;
        }
        visit.reload(&owner(true, false));
        let mut bob = visit.visitor("bob").await;
        for (type_, name) in [("set", "knock"), ("get", "knock"), ("set", "withdraw")] {
            let reply = ask(&mut bob, type_, name).await;
            assert_eq!(
                error(&reply, "forbidden", "auth").as_deref(),
                Some("visitors cannot join calls on this server")
            );
        }
        assert_eq!(count_rows(&visit, BOB).await, 0);
    }
}

#[tokio::test]
async fn no_live_call_means_no_waiting_room() {
    let visit = Visit::start(&owner(true, true)).await;
    let _host = visit.fixture.creator().await;
    let mut bob = visit.visitor("bob").await;
    for (type_, name) in [("set", "knock"), ("get", "knock"), ("set", "withdraw")] {
        error(
            &ask(&mut bob, type_, name).await,
            "item-not-found",
            "cancel",
        );
    }
}

#[tokio::test]
async fn a_room_without_a_catalog_row_has_no_waiting_room() {
    let (visit, mut host) = live().await;
    visit
        .fixture
        .database
        .guard()
        .await
        .expect("database")
        .execute("DELETE FROM channels WHERE id='notices'", ())
        .await
        .expect("remove catalog row");
    let mut bob = visit.visitor("bob").await;
    for client in [&mut bob, &mut host] {
        for (type_, name) in [("set", "knock"), ("get", "knock"), ("set", "withdraw")] {
            error(&ask(client, type_, name).await, "item-not-found", "cancel");
        }
    }
}

#[tokio::test]
async fn removed_accounts_cannot_knock() {
    let (visit, _host) = live().await;
    let binding = visit.binding().await;
    let mut bob = visit.visitor("bob").await;
    status(&ask(&mut bob, "set", "knock").await, "waiting");
    visit
        .fixture
        .database
        .guard()
        .await
        .expect("database")
        .execute(
            "INSERT INTO call_admission (binding_id, account, decision) VALUES (?, ?, 'removed')",
            waddle_server::db_params![binding.id.to_string(), BOB],
        )
        .await
        .expect("store a removal");
    let reply = ask(&mut bob, "set", "knock").await;
    assert_eq!(
        error(&reply, "forbidden", "auth").as_deref(),
        Some("a moderator removed you from this call")
    );
    status(&ask(&mut bob, "get", "knock").await, "waiting");
    empty(&ask(&mut bob, "set", "withdraw").await);
}

#[tokio::test]
async fn three_denials_stop_new_waits_for_the_call() {
    let (visit, _host) = live().await;
    let mut bob = visit.visitor("bob").await;
    status(&ask(&mut bob, "set", "knock").await, "waiting");
    visit.fixture.database.guard().await.expect("database").execute(
        "UPDATE call_waiting_room SET state='denied', denial_count=3, waiting_device=NULL, expires_at_ms=NULL, waiter_notice=NULL, waiter_device=NULL, moderator_notice=NULL WHERE account=?",
        waddle_server::db_params![BOB],
    ).await.expect("store three denials");
    status(&ask(&mut bob, "get", "knock").await, "denied");
    error(
        &ask(&mut bob, "set", "knock").await,
        "not-allowed",
        "cancel",
    );
}

#[tokio::test]
async fn only_three_waits_can_start_in_fifteen_minutes() {
    let (visit, _host) = live().await;
    let mut bob = visit.visitor("bob").await;
    for _ in 0..3 {
        status(&ask(&mut bob, "set", "knock").await, "waiting");
        empty(&ask(&mut bob, "set", "withdraw").await);
    }
    error(
        &ask(&mut bob, "set", "knock").await,
        "policy-violation",
        "wait",
    );
    visit
        .fixture
        .database
        .guard()
        .await
        .expect("database")
        .execute(
            "UPDATE call_waiting_room SET oldest_wait_at_ms=? WHERE account=?",
            waddle_server::db_params![now_ms() - 901_000, BOB],
        )
        .await
        .expect("age out the first wait");
    status(&ask(&mut bob, "set", "knock").await, "waiting");
}

#[tokio::test]
async fn past_expiry_reads_as_expired_and_frees_one_of_fifty_places() {
    let (visit, _host) = live().await;
    let binding = visit.binding().await;
    let mut bob = visit.visitor("bob").await;
    status(&ask(&mut bob, "set", "knock").await, "waiting");
    let mut carol = visit.visitor("carol").await;
    let time = now_ms();
    {
        let db = visit.fixture.database.guard().await.expect("database");
        for index in 0..49 {
            let account = format!("queued-{index}@other.example");
            let device = format!("{account}/web");
            db.execute(
                "INSERT INTO call_waiting_room
                 (binding_id, account, state, changed_at_ms, waiting_device, expires_at_ms, last_wait_at_ms)
                 VALUES (?, ?, 'waiting', ?, ?, ?, ?)",
                waddle_server::db_params![binding.id.to_string(), account, time, device, time + 300_000, time],
            ).await.expect("seed a waiting account");
        }
    }
    error(
        &ask(&mut carol, "set", "knock").await,
        "resource-constraint",
        "wait",
    );
    visit
        .fixture
        .database
        .guard()
        .await
        .expect("database")
        .execute(
            "UPDATE call_waiting_room SET expires_at_ms=?, last_wait_at_ms=? WHERE account=?",
            waddle_server::db_params![time - 1, time - 300_001, BOB],
        )
        .await
        .expect("age past the expiry");
    status(&ask(&mut bob, "get", "knock").await, "expired");
    empty(&ask(&mut bob, "set", "withdraw").await);
    status(&ask(&mut bob, "get", "knock").await, "expired");
    status(&ask(&mut carol, "set", "knock").await, "waiting");
}

#[tokio::test]
async fn requests_share_the_room_call_rate_limit_across_devices() {
    let (visit, _host) = live().await;
    let mut bob = visit.visitor("bob").await;
    let mut other = phone(&visit).await;
    visit.reload(&owner(true, false));
    for _ in 0..60 {
        error(&ask(&mut bob, "get", "knock").await, "forbidden", "auth");
    }
    error(
        &ask(&mut other, "set", "knock").await,
        "policy-violation",
        "wait",
    );
    error(
        &ask(&mut other, "set", "withdraw").await,
        "policy-violation",
        "wait",
    );
    assert_eq!(count_rows(&visit, BOB).await, 0);
}

#[tokio::test]
async fn ending_the_call_removes_waits() {
    let (visit, mut host) = live().await;
    let binding = visit.binding().await;
    let mut bob = visit.visitor("bob").await;
    status(&ask(&mut bob, "set", "knock").await, "waiting");
    assert!(matches!(
        hang_up(&mut host, "host", None).await,
        Iq::Result { .. }
    ));
    visit
        .fixture
        .manager
        .end_confirmed(&binding, BindingEndReason::Completed)
        .await
        .expect("confirm the call ended");
    error(
        &ask(&mut bob, "get", "knock").await,
        "item-not-found",
        "cancel",
    );
    waddle_server::test_support::run_admission_notice_pass(
        &visit.fixture.state,
        &visit.fixture.manager,
    )
    .await;
    assert_eq!(count_rows(&visit, BOB).await, 0);
}

#[tokio::test]
async fn malformed_requests_and_resource_addresses_never_open_a_wait() {
    let (visit, _host) = live().await;
    let mut bob = visit.visitor("bob").await;
    for (type_, payload) in [
        (
            "set",
            Element::builder("knock", NS)
                .attr(minidom::rxml::xml_ncname!("status").to_owned(), "admitted")
                .build(),
        ),
        (
            "set",
            Element::builder("knock", NS)
                .append(Element::builder("person", NS).build())
                .build(),
        ),
        (
            "get",
            Element::builder("knock", NS).append("unexpected").build(),
        ),
        ("get", Element::builder("withdraw", NS).build()),
        ("set", Element::builder("unknown", NS).build()),
    ] {
        let reply = bob.iq(type_, ROOM, "malformed", payload).await;
        error(&reply, "bad-request", "modify");
    }
    let reply = bob
        .iq(
            "set",
            "notices@muc.example.com/alice",
            "resource",
            Element::builder("knock", NS).build(),
        )
        .await;
    error(&reply, "bad-request", "modify");
    let service = bob
        .iq(
            "set",
            "muc.example.com",
            "service",
            Element::builder("knock", NS).build(),
        )
        .await;
    error(&service, "bad-request", "modify");
    assert_eq!(count_rows(&visit, BOB).await, 0);
}

#[tokio::test]
async fn an_own_tenant_account_waits_at_everyone() {
    let (visit, mut host) = live().await;
    set_room_level(&mut host.0, &room(), "everyone").await;
    let mut local = Client(visit.fixture.client("local").await);
    let expiry = status(&ask(&mut local, "set", "knock").await, "waiting");
    assert_eq!(
        status(&ask(&mut local, "get", "knock").await, "waiting"),
        expiry
    );
    empty(&ask(&mut local, "set", "withdraw").await);
    status(&ask(&mut local, "get", "knock").await, "none");
}

#[tokio::test]
async fn own_tenant_accounts_get_the_room_entry_error_of_a_join() {
    let (visit, mut host) = live().await;
    let mut banned = Client(visit.fixture.client("bob").await);
    set_affiliation(&mut host, "bob@example.com", Affiliation::Outcast).await;
    blocked_join_matches_requests(&mut banned, "forbidden").await;
    assert_eq!(count_rows(&visit, "bob@example.com").await, 0);
}

/// Set the times of Bob's wait, which started at `start`.
async fn started_at(visit: &Visit, start: i64) {
    visit
        .fixture
        .database
        .guard()
        .await
        .expect("database")
        .execute(
            "UPDATE call_waiting_room SET changed_at_ms=?1, last_wait_at_ms=?1,
             expires_at_ms=iif(state='waiting', ?1 + 300000, NULL) WHERE account=?2",
            waddle_server::db_params![start, BOB],
        )
        .await
        .expect("move the wait");
}

#[tokio::test]
async fn a_person_can_knock_again_after_an_unanswered_wait() {
    let (visit, _host) = live().await;
    let mut bob = visit.visitor("bob").await;
    status(&ask(&mut bob, "set", "knock").await, "waiting");
    started_at(&visit, now_ms() - 300_001).await;
    status(&ask(&mut bob, "get", "knock").await, "expired");
    status(&ask(&mut bob, "set", "knock").await, "waiting");
    status(&ask(&mut bob, "get", "knock").await, "waiting");
}

#[tokio::test]
async fn a_clock_that_steps_back_does_not_stop_a_new_knock() {
    let (visit, _host) = live().await;
    let mut bob = visit.visitor("bob").await;
    status(&ask(&mut bob, "set", "knock").await, "waiting");
    empty(&ask(&mut bob, "set", "withdraw").await);
    // The clock was a minute ahead when Bob knocked first.
    started_at(&visit, now_ms() + 60_000).await;
    status(&ask(&mut bob, "set", "knock").await, "waiting");
}

async fn advertises(client: &mut Client) -> bool {
    let reply = client
        .iq(
            "get",
            ROOM,
            "disco",
            Element::builder("query", DISCO_INFO_NS).build(),
        )
        .await;
    assert_eq!(reply.attr("type"), Some("result"), "{reply:?}");
    reply
        .get_child("query", DISCO_INFO_NS)
        .expect("room disco")
        .children()
        .any(|feature| feature.is("feature", DISCO_INFO_NS) && feature.attr("var") == Some(NS))
}

#[tokio::test]
async fn room_disco_only_offers_admission_where_calls_are_served() {
    let (visit, mut host) = live().await;
    let mut bob = visit.visitor("bob").await;
    assert!(advertises(&mut host).await);
    assert!(advertises(&mut bob).await);

    visit.reload(&owner(true, false));
    assert!(advertises(&mut host).await);
    assert!(!advertises(&mut bob).await);

    visit.reload(&owner(false, false));
    assert!(!advertises(&mut host).await);
}

async fn report_unadmitted(
    app: &axum::Router,
    manager: &waddle_server::call_binding_runtime::CallBindingManager,
) -> axum::http::StatusCode {
    use waddle_sfu::{CallId, ParticipantAttributes};

    let binding = manager
        .resolve_existing(&CallId::try_new(ROOM).expect("room call"))
        .await
        .expect("read the binding")
        .expect("the call outlives the restart");
    super::deliver_audit_webhook(
        app,
        serde_json::json!({
            "event": "participant_joined",
            "id": "EV_unadmitted",
            "createdAt": chrono::Utc::now().timestamp().to_string(),
            "room": {"name": ROOM, "sid": "RM_visit"},
            "participant": {
                "identity": "bob@other.example/web",
                "sid": "PA_visit",
                "attributes": ParticipantAttributes {
                    binding_id: Some(binding.id),
                    ..ParticipantAttributes::default()
                }
            }
        }),
    )
    .await
}

#[tokio::test]
async fn a_new_server_state_reads_the_old_wait() {
    use waddle_server::test_support::{
        attach_co_hosted_room_hosts, livekit_application_router,
        websocket_state_with_durable_calls_across_tenants,
    };

    use super::participant_notices::Fixture;
    use super::provider;
    use super::visitor_room_calls::{home, OWNER};

    let (visit, host) = live().await;
    let mut bob = visit.visitor("bob").await;
    let expiry = status(&ask(&mut bob, "set", "knock").await, "waiting");
    let owner_db = visit.fixture.database.clone();
    let visitor_db = visit.home_database.clone();
    drop((host, bob, visit));

    let (descriptor, shared, _) = provider();
    let (state, database, manager) = websocket_state_with_durable_calls_across_tenants(
        descriptor,
        shared,
        &owner(true, true),
        Default::default(),
        owner_db,
        Duration::from_secs(60),
        &[(home(), visitor_db)],
    )
    .await;
    attach_co_hosted_room_hosts(&state);
    // The room is not loaded yet. A participant the SFU reports now cannot be
    // judged, so the report is refused and LiveKit sends it again.
    state.deps.app_state.node_lifecycle.serve();
    let app = livekit_application_router(std::sync::Arc::clone(&state));
    assert_eq!(
        report_unadmitted(&app, &manager).await,
        axum::http::StatusCode::SERVICE_UNAVAILABLE
    );
    let restart = Fixture::serve(state, database, manager).await;
    let mut alice = restart.authenticated_at(OWNER, "alice").await;
    alice
        .bind("restart")
        .await
        .expect("host binds after restart");
    let joined = Client(alice).join(ROOM, "alice").await;
    assert_eq!(joined.attr("type"), None, "{joined:?}");
    let mut bob = restart.authenticated_at(HOME, "bob").await;
    bob.bind("restart")
        .await
        .expect("visitor binds after restart");
    assert_eq!(
        status(&ask(&mut Client(bob), "get", "knock").await, "waiting"),
        expiry
    );
}

#[tokio::test]
async fn a_stream_from_another_server_cannot_knock() {
    use std::sync::Arc;

    use crate::xep0045_s2s_inbound_muc::s2s_inbound_muc_support::{
        remote_set, Hosted, Wiring, BOB as REMOTE_BOB,
    };

    let (visit, _host) = live().await;
    let hosted = Hosted::serve(
        Wiring::new(|_| {}).await,
        Arc::clone(&visit.fixture.state),
        Default::default(),
    )
    .await;
    hosted
        .peer_sends(remote_set(
            REMOTE_BOB,
            ROOM,
            "remote-knock",
            Element::builder("knock", NS).build(),
        ))
        .await;
    let reply = hosted
        .at_peer(|stanza| stanza.name() == "iq" && stanza.attr("id") == Some("remote-knock"))
        .await
        .expect("a refusal for the remote stream");
    assert_eq!(reply.attr("type"), Some("error"), "{reply:?}");
    assert_eq!(condition(&reply), Some("service-unavailable"), "{reply:?}");
    assert_eq!(count_rows(&visit, "bob@home-b.test").await, 0);
}
