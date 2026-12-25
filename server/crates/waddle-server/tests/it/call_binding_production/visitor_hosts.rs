//! #3349: an account of another tenant of the same server as the host of a
//! room (ADR-0020 D8).
//!
//! `example.com` owns the room `notices` and `alice`, its administrator,
//! grants; `bob@other.example` is the visitor. Everything crosses the real
//! WebSocket of one server.

use minidom::Element;
use waddle_server::audit_trail::{AuditActor, AuditTrailStore, CallAuditEvent, CallParticipant};
use waddle_server::db::lineage::LineageUuid;
use waddle_server::db::Database;
use waddle_server::server::tenancy_bootstrap::TenantManifestSpec;
use waddle_server::test_support::{
    make_server_owner, reload_tenants, remove_tenant, serve_tenant, store_room_standing,
    sweep_visitor_hosts_after, tenant_lineage,
};
use waddle_ws_test_support::iq::round_trip;
use waddle_ws_test_support::WsXmppClient;
use waddle_xmpp::admin::{NS_CALL_LOCK, NS_CALL_MUTE_ALL, NS_CALL_UNLOCK};
use waddle_xmpp::muc::admin::{build_admin_items_query, AdminItem, NS_MUC_OWNER};
use waddle_xmpp::xep::xep0050::NS_COMMANDS;
use waddle_xmpp::xep::xep0430::NS_MAM;
use waddle_xmpp::{Affiliation, Role};
use waddle_xmpp_core::disco::info::DISCO_INFO_NS;
use waddle_xmpp_core::disco::items::DISCO_ITEMS_NS;
use xmpp_parsers::iq::Iq;
use xmpp_parsers::stanza_error::{DefinedCondition, StanzaError};

use super::participant_notices::{full_jid, join_call, join_call_response};
use super::visitor_room_calls::{
    bob_in_call, condition, home, leaves, lose, resumable, third, token, Visit, DEN, HOME, NS_SM,
    OWNER, ROOM, THIRD,
};
use crate::co_hosted_tenant_federation::{Client, ARRIVES};
use crate::xep0050_call_mute_all_ws::{
    assert_error, discover, execute, members_only_form, set_lock,
};

const BOB: &str = "bob@other.example";
const CAROL: &str = "carol@other.example";
const DAVE: &str = "dave@other.example";
const ALICE: &str = "alice@example.com";

/// The owning tenant, trusting the homes `trusted`.
fn owner_trusting(trusted: &[&str]) -> TenantManifestSpec {
    serde_json::from_value(serde_json::json!({
        "tenantId": OWNER, "admins": [], "hostnames": [OWNER],
        "calls": {"enabled": true, "visitorsEnabled": true},
        "federation": {"trustedHomes": trusted}
    }))
    .expect("owner manifest")
}

fn affiliate(account: &str, affiliation: Affiliation) -> AdminItem {
    AdminItem {
        jid: Some(account.parse().expect("account")),
        nick: None,
        affiliation: Some(affiliation),
        role: None,
        reason: None,
    }
}

/// A visitor is seated under its address, whatever nickname it asks for.
fn give_role(nick: &str, role: Role) -> AdminItem {
    AdminItem {
        jid: None,
        nick: Some(nick.to_owned()),
        affiliation: None,
        role: Some(role),
        reason: None,
    }
}

/// Send a `muc#admin` set to `room` and return its refusal, if refused.
async fn administer(
    client: &mut WsXmppClient,
    room: &str,
    id: &str,
    items: &[AdminItem],
) -> Result<(), Box<StanzaError>> {
    let answer = round_trip(
        client,
        Iq::Set {
            from: None,
            to: Some(room.parse().expect("room")),
            id: id.to_owned(),
            payload: build_admin_items_query(items),
        },
    )
    .await;
    match answer {
        Iq::Result { .. } => Ok(()),
        Iq::Error { error, .. } => Err(Box::new(error)),
        other => panic!("not an answer: {other:?}"),
    }
}

fn text(error: &StanzaError) -> &str {
    error.texts.values().next().map_or("", String::as_str)
}

/// The `<text/>` of a presence error.
fn refusal_text(presence: &Element) -> String {
    presence
        .children()
        .find(|child| child.name() == "error")
        .and_then(|error| error.children().find(|child| child.name() == "text"))
        .map(Element::text)
        .unwrap_or_default()
}

fn role(presence: &Element) -> Option<&str> {
    presence
        .children()
        .find(|child| child.name() == "x" && child.ns().ends_with("#user"))?
        .children()
        .find(|child| child.name() == "item")?
        .attr("role")
}

async fn bound_standings(database: &Database) -> Vec<(String, String)> {
    let guard = database.guard().await.expect("database");
    let mut rows = guard
        .query(
            "SELECT account, standing FROM visitor_standings ORDER BY account",
            (),
        )
        .await
        .expect("bindings");
    let mut bound = Vec::new();
    while let Some(row) = rows.next().await.expect("row") {
        bound.push((row.get(0).expect("account"), row.get(1).expect("standing")));
    }
    bound
}

/// A server whose room `notices` is loaded, with its administrator in it.
pub(super) async fn hosted(trusted: &[&str]) -> (Visit, WsXmppClient) {
    let visit = Visit::start(&owner_trusting(trusted)).await;
    let alice = visit.fixture.creator().await;
    (visit, alice)
}

#[tokio::test]
async fn a_visitor_of_a_trusted_home_is_granted_a_standing_and_hosts_the_room() {
    let (visit, mut alice) = hosted(&[]).await;
    let refused = administer(
        &mut alice,
        ROOM,
        "early",
        &[affiliate(BOB, Affiliation::Owner)],
    )
    .await
    .expect_err("the home is not listed");
    assert_eq!(refused.defined_condition, DefinedCondition::NotAllowed);
    assert!(
        text(&refused).contains("other.example")
            && text(&refused).contains("federation.trustedHomes"),
        "{refused:?}"
    );
    assert!(bound_standings(&visit.fixture.database).await.is_empty());

    visit.reload(&owner_trusting(&[HOME]));
    administer(
        &mut alice,
        ROOM,
        "grant",
        &[affiliate(BOB, Affiliation::Owner)],
    )
    .await
    .expect("granted");
    assert_eq!(
        bound_standings(&visit.fixture.database).await,
        vec![(BOB.to_owned(), "owner".to_owned())]
    );

    let mut bob = visit.visitor("bob").await;
    let seated = bob.join(ROOM, "bob").await;
    assert_eq!(role(&seated), Some("moderator"), "{seated:?}");
    let mut carol = visit.visitor("carol").await;
    carol.join(ROOM, "carol").await;
    administer(
        &mut bob.0,
        ROOM,
        "admit",
        &[affiliate("carol@other.example", Affiliation::Member)],
    )
    .await
    .expect("an owner administers the room");
    administer(&mut bob.0, ROOM, "kick", &[give_role(CAROL, Role::None)])
        .await
        .expect("a moderator removes an occupant");
    let form = bob
        .iq(
            "get",
            ROOM,
            "form",
            Element::builder("query", NS_MUC_OWNER).build(),
        )
        .await;
    assert_eq!(form.attr("type"), Some("result"), "{form:?}");
}

#[tokio::test]
async fn an_unlisted_home_ends_the_authority_of_its_accounts_at_the_next_request() {
    let (visit, mut alice) = hosted(&[HOME]).await;
    administer(
        &mut alice,
        ROOM,
        "grant",
        &[affiliate(BOB, Affiliation::Admin)],
    )
    .await
    .expect("granted");
    let mut bob = visit.visitor("bob").await;
    bob.join(ROOM, "bob").await;

    visit.reload(&owner_trusting(&[]));
    let refused = administer(
        &mut bob.0,
        ROOM,
        "late",
        &[affiliate("carol@other.example", Affiliation::Member)],
    )
    .await
    .expect_err("the home is no longer trusted");
    assert_eq!(refused.defined_condition, DefinedCondition::Forbidden);
    let refused = administer(&mut bob.0, ROOM, "kick", &[give_role("alice", Role::None)])
        .await
        .expect_err("nor is its moderator role");
    assert_eq!(refused.defined_condition, DefinedCondition::Forbidden);

    // The room is open to anybody, but not to a standing that is void.
    let mut second = visit.visitor("bobby").await;
    assert_eq!(condition(&second.join(ROOM, "bobby").await), None);
    bob.0.close().await.expect("close the stream");
    let mut bob = Client(visit.fixture.authenticated_at(HOME, "bob").await);
    bob.0.bind("again").await.expect("bind");
    let refused = bob.join(ROOM, "bob").await;
    assert_eq!(condition(&refused), Some("forbidden"), "{refused:?}");
    assert_eq!(
        refusal_text(&refused),
        "Your standing in this room is not in force: other.example is not in this \
         community's `federation.trustedHomes`."
    );
}

#[tokio::test]
async fn another_holder_of_the_homes_domain_inherits_nothing() {
    let (visit, mut alice) = hosted(&[HOME]).await;
    administer(
        &mut alice,
        ROOM,
        "grant",
        &[affiliate(BOB, Affiliation::Owner)],
    )
    .await
    .expect("granted");
    let first = tenant_lineage(&visit.fixture.state, HOME);
    assert!(first.is_some());
    let trusting = owner_trusting(&[HOME]);

    remove_tenant(&visit.fixture.state, HOME, &[trusting.clone(), third()]).await;
    visit.reload(&trusting);
    let database = Database::in_memory("a-new-holder").await.expect("database");
    serve_tenant(
        &visit.fixture.state,
        HOME,
        database,
        Some(LineageUuid::new()),
    )
    .await;
    let mut bob = visit.visitor("bob").await;
    let refused = bob.join(ROOM, "bob").await;
    assert_eq!(condition(&refused), Some("forbidden"), "{refused:?}");
    assert_eq!(
        refusal_text(&refused),
        "Your standing was granted before your server changed. Ask an owner to grant it again."
    );
    bob.0.close().await.expect("close the stream");

    // The tenant the standing was granted to comes back with its own data.
    remove_tenant(&visit.fixture.state, HOME, &[trusting.clone(), third()]).await;
    visit.reload(&trusting);
    serve_tenant(
        &visit.fixture.state,
        HOME,
        visit.home_database.clone(),
        first,
    )
    .await;
    // On another device: the end of the first session may not have been
    // recorded before its tenant went.
    visit.fixture.register(HOME, "bob").await;
    let mut bob = Client(visit.fixture.authenticated_at(HOME, "bob").await);
    bob.0.bind("tablet").await.expect("bind");
    let seated = bob.join(ROOM, "bob").await;
    assert_eq!(role(&seated), Some("moderator"), "{seated:?}");
}

#[tokio::test]
async fn a_home_without_a_lineage_is_granted_no_standing() {
    let (visit, mut alice) = hosted(&[HOME]).await;
    let trusting = owner_trusting(&[HOME]);
    remove_tenant(&visit.fixture.state, HOME, &[trusting.clone(), third()]).await;
    visit.reload(&trusting);
    serve_tenant(
        &visit.fixture.state,
        HOME,
        visit.home_database.clone(),
        None,
    )
    .await;

    let refused = administer(
        &mut alice,
        ROOM,
        "grant",
        &[affiliate(BOB, Affiliation::Admin)],
    )
    .await
    .expect_err("nothing to bind it to");
    assert_eq!(refused.defined_condition, DefinedCondition::NotAllowed);
    // A standing without authority needs no binding.
    administer(
        &mut alice,
        ROOM,
        "member",
        &[affiliate(BOB, Affiliation::Member)],
    )
    .await
    .expect("a member");
}

#[tokio::test]
async fn a_revoked_standing_and_a_refused_batch_leave_no_binding() {
    let (visit, mut alice) = hosted(&[HOME]).await;
    administer(
        &mut alice,
        ROOM,
        "own",
        &[affiliate(ALICE, Affiliation::Owner)],
    )
    .await
    .expect("the room's own owner");
    let refused = administer(
        &mut alice,
        ROOM,
        "swap",
        &[
            affiliate(BOB, Affiliation::Owner),
            affiliate(ALICE, Affiliation::Member),
        ],
    )
    .await
    .expect_err("a visitor does not replace the last owner of the room's own tenant");
    assert_eq!(refused.defined_condition, DefinedCondition::Conflict);
    assert!(bound_standings(&visit.fixture.database).await.is_empty());

    administer(
        &mut alice,
        ROOM,
        "grant",
        &[affiliate(BOB, Affiliation::Owner)],
    )
    .await
    .expect("granted");
    administer(
        &mut alice,
        ROOM,
        "lower",
        &[affiliate(BOB, Affiliation::Admin)],
    )
    .await
    .expect("lowered");
    assert_eq!(
        bound_standings(&visit.fixture.database).await,
        vec![(BOB.to_owned(), "admin".to_owned())]
    );
    administer(
        &mut alice,
        ROOM,
        "revoke",
        &[affiliate(BOB, Affiliation::None)],
    )
    .await
    .expect("revoked");
    assert!(bound_standings(&visit.fixture.database).await.is_empty());

    let mut bob = visit.visitor("bob").await;
    let seated = bob.join(ROOM, "bob").await;
    assert_eq!(role(&seated), Some("participant"), "{seated:?}");
}

/// The binding is written before the standing. When the standing cannot be
/// written, the account keeps the one it had, with what bound it.
#[tokio::test]
async fn a_promotion_that_cannot_be_stored_leaves_the_standing_as_it_was() {
    let (visit, mut alice) = hosted(&[HOME]).await;
    grant(&mut alice, BOB, Affiliation::Admin).await;
    {
        let guard = visit.fixture.database.guard().await.expect("database");
        guard
            .execute(
                "CREATE TRIGGER refuse_owner BEFORE INSERT ON permission_tuples \
                 WHEN NEW.relation = 'owner' \
                 BEGIN SELECT RAISE(ABORT, 'injected failure'); END",
                (),
            )
            .await
            .expect("trigger");
    }

    let failed = administer(
        &mut alice,
        ROOM,
        "promote",
        &[
            affiliate(BOB, Affiliation::Owner),
            affiliate(CAROL, Affiliation::Admin),
        ],
    )
    .await
    .expect_err("the standing cannot be stored");
    assert_eq!(
        failed.defined_condition,
        DefinedCondition::InternalServerError
    );
    let failed = administer(
        &mut alice,
        ROOM,
        "new",
        &[affiliate(CAROL, Affiliation::Owner)],
    )
    .await
    .expect_err("the standing cannot be stored");
    assert_eq!(
        failed.defined_condition,
        DefinedCondition::InternalServerError
    );

    assert_eq!(
        bound_standings(&visit.fixture.database).await,
        vec![(BOB.to_owned(), "admin".to_owned())]
    );
    let mut bob = visit.visitor("bob").await;
    let seated = bob.join(ROOM, "bob").await;
    assert_eq!(role(&seated), Some("moderator"), "{seated:?}");
}

#[tokio::test]
async fn a_moderator_role_needs_a_trusted_home_when_it_is_given_and_used() {
    let (visit, mut alice) = hosted(&[]).await;
    let mut bob = visit.visitor("bob").await;
    bob.join(ROOM, "bob").await;
    let mut carol = visit.visitor("carol").await;
    carol.join(ROOM, "carol").await;
    let mut dave = visit.visitor("dave").await;
    dave.join(ROOM, "dave").await;
    let refused = administer(
        &mut alice,
        ROOM,
        "early",
        &[give_role(BOB, Role::Moderator)],
    )
    .await
    .expect_err("the home is not listed");
    assert_eq!(refused.defined_condition, DefinedCondition::NotAllowed);
    assert!(
        text(&refused).contains("federation.trustedHomes"),
        "{refused:?}"
    );

    visit.reload(&owner_trusting(&[HOME]));
    administer(&mut alice, ROOM, "give", &[give_role(BOB, Role::Moderator)])
        .await
        .expect("given");
    assert!(
        bound_standings(&visit.fixture.database).await.is_empty(),
        "a role is not stored"
    );
    administer(&mut bob.0, ROOM, "kick", &[give_role(CAROL, Role::None)])
        .await
        .expect("used");

    visit.reload(&owner_trusting(&[]));
    let refused = administer(&mut bob.0, ROOM, "late", &[give_role(DAVE, Role::None)])
        .await
        .expect_err("the home is no longer trusted");
    assert_eq!(refused.defined_condition, DefinedCondition::Forbidden);
}

/// The default tenant is a home like any other, and another tenant may own
/// the room.
#[tokio::test]
async fn an_account_of_the_default_tenant_hosts_a_room_of_another() {
    let visit = Visit::start(&owner_trusting(&[])).await;
    let trusting: TenantManifestSpec = serde_json::from_value(serde_json::json!({
        "tenantId": THIRD, "admins": ["dave@third.example"], "hostnames": [THIRD],
        "calls": {"enabled": true}, "federation": {"trustedHomes": [OWNER]}
    }))
    .expect("third manifest");
    reload_tenants(
        &visit.fixture.state,
        &[owner_trusting(&[]), home(), trusting],
    );
    make_server_owner(&visit.fixture.state, "dave@third.example").await;
    let mut dave = Client(visit.fixture.client_at(THIRD, "dave").await);
    dave.join(DEN, "dave").await;
    administer(
        &mut dave.0,
        DEN,
        "grant",
        &[affiliate(ALICE, Affiliation::Admin)],
    )
    .await
    .expect("granted");
    let mut alice = Client(visit.fixture.client("alice").await);
    let seated = alice.join(DEN, "alice").await;
    assert_eq!(role(&seated), Some("moderator"), "{seated:?}");
}

/// Whoever administers a tenant holds a role in the deployment. In another
/// tenant's open room it is an ordinary visitor, listed home or not.
#[tokio::test]
async fn an_administrator_at_home_enters_an_open_room_as_anybody_may() {
    let (visit, _alice) = hosted(&[]).await;
    let root: TenantManifestSpec = serde_json::from_value(serde_json::json!({
        "tenantId": HOME, "admins": ["root@other.example"], "hostnames": [HOME]
    }))
    .expect("home manifest");
    make_server_owner(&visit.fixture.state, "root@other.example").await;
    let first = visit.visitor("root").await;
    first.0.close().await.expect("close the stream");
    for trusted in [&[][..], &[HOME][..]] {
        reload_tenants(
            &visit.fixture.state,
            &[owner_trusting(trusted), root.clone(), third()],
        );
        let mut client = Client(visit.fixture.authenticated_at(HOME, "root").await);
        client.0.bind("web").await.expect("bind");
        let seated = client.join(ROOM, "root").await;
        assert_eq!(role(&seated), Some("participant"), "{seated:?}");
        client.0.close().await.expect("close the stream");
    }
}

/// Grant `account` the standing `affiliation` in the room.
pub(super) async fn grant(alice: &mut WsXmppClient, account: &str, affiliation: Affiliation) {
    administer(alice, ROOM, "grant", &[affiliate(account, affiliation)])
        .await
        .expect("granted");
}

/// The payload of a result.
fn result(answer: Iq) -> Option<Element> {
    match answer {
        Iq::Result { payload, .. } => payload,
        other => panic!("expected a result, received {other:?}"),
    }
}

fn refused_with(answer: Iq) -> StanzaError {
    match answer {
        Iq::Error { error, .. } => error,
        other => panic!("expected a refusal, received {other:?}"),
    }
}

fn vars(info: &Element) -> Vec<&str> {
    info.children()
        .filter(|child| child.name() == "feature")
        .filter_map(|feature| feature.attr("var"))
        .collect()
}

#[tokio::test]
async fn a_visitor_host_finds_and_runs_the_rooms_call_commands() {
    let (visit, mut alice) = hosted(&[HOME]).await;
    grant(&mut alice, BOB, Affiliation::Admin).await;
    join_call(&mut alice, "host").await;
    let mut bob = bob_in_call(&visit).await.0;

    let info = result(discover(&mut bob, to_room(), DISCO_INFO_NS, None).await).expect("info");
    assert!(vars(&info).contains(&NS_COMMANDS), "{info:?}");
    let list = result(discover(&mut bob, to_room(), DISCO_ITEMS_NS, Some(NS_COMMANDS)).await)
        .expect("a list");
    let offered: Vec<_> = list
        .children()
        .filter_map(|item| item.attr("node"))
        .collect();
    assert!(offered.contains(&NS_CALL_LOCK), "{offered:?}");
    assert!(offered.contains(&NS_CALL_MUTE_ALL), "{offered:?}");
    assert!(!offered.contains(&NS_CALL_UNLOCK), "{offered:?}");
    let command = result(discover(&mut bob, to_room(), DISCO_INFO_NS, Some(NS_CALL_LOCK)).await)
        .expect("a description");
    assert_eq!(command.attr("node"), Some(NS_CALL_LOCK));

    result(set_lock(&mut bob, NS_CALL_LOCK).await);
    let list = result(discover(&mut bob, to_room(), DISCO_ITEMS_NS, Some(NS_COMMANDS)).await)
        .expect("a list");
    assert!(
        list.children()
            .any(|item| item.attr("node") == Some(NS_CALL_UNLOCK)),
        "the call is locked: {list:?}"
    );
    result(set_lock(&mut bob, NS_CALL_UNLOCK).await);
    result(execute(&mut bob, to_room()).await);

    // The owning tenant's trail names the visitor; its home's has nothing.
    let recorded = AuditTrailStore::new(visit.fixture.database.clone())
        .read_host_mute_all(10)
        .await
        .expect("the owner's trail");
    let [record] = recorded.as_slice() else {
        panic!("expected one record, got {recorded:?}");
    };
    let CallAuditEvent::HostMuteAll {
        actor: AuditActor::Participant(CallParticipant::Visitor(host)),
        ..
    } = record.event()
    else {
        panic!("expected the visitor, got {record:?}");
    };
    assert_eq!(host.account.to_string(), BOB);
    assert_eq!(host.tenant.as_str(), HOME);
    assert!(AuditTrailStore::new(visit.home_database.clone())
        .read_host_mute_all(10)
        .await
        .expect("the home's trail")
        .is_empty());
}

fn to_room() -> jid::Jid {
    ROOM.parse().expect("room")
}

#[tokio::test]
async fn the_call_commands_are_for_hosts_whose_standing_counts() {
    let (visit, mut alice) = hosted(&[HOME]).await;
    grant(&mut alice, BOB, Affiliation::Admin).await;
    join_call(&mut alice, "host").await;
    let mut bob = bob_in_call(&visit).await.0;
    let mut carol = visit.visitor("carol").await;
    carol.join(ROOM, "carol").await;

    // An ordinary visitor is answered as an ordinary member is.
    assert_error(
        discover(&mut carol.0, to_room(), DISCO_ITEMS_NS, Some(NS_COMMANDS)).await,
        DefinedCondition::ItemNotFound,
    );
    assert_error(
        set_lock(&mut carol.0, NS_CALL_LOCK).await,
        DefinedCondition::Forbidden,
    );

    visit.reload(&owner_trusting(&[]));
    let list = discover(&mut bob, to_room(), DISCO_ITEMS_NS, Some(NS_COMMANDS)).await;
    for answer in [list, set_lock(&mut bob, NS_CALL_LOCK).await] {
        let refused = refused_with(answer);
        assert_eq!(refused.defined_condition, DefinedCondition::Forbidden);
        assert!(
            text(&refused).contains("other.example")
                && text(&refused).contains("federation.trustedHomes"),
            "{refused:?}"
        );
    }

    // A tenant that takes no visitors into its calls offers them no command.
    let mut closed = owner_trusting(&[HOME]);
    closed.calls.as_mut().expect("calls").visitors_enabled = Some(false);
    visit.reload(&closed);
    refused_with(set_lock(&mut bob, NS_CALL_LOCK).await);
    let info = result(discover(&mut bob, to_room(), DISCO_INFO_NS, None).await).expect("info");
    assert!(!vars(&info).contains(&NS_COMMANDS), "{info:?}");
}

/// The presence that tells `client` that it is out of the room, not that
/// another is.
async fn removal(client: &mut Client) -> (Vec<String>, String) {
    let own = [ROOM, "/", full_jid(&client.0).to_bare().as_str()].concat();
    let presence = client
        .receives(ARRIVES, |stanza| {
            stanza.name() == "presence"
                && stanza.attr("type") == Some("unavailable")
                && stanza.attr("from") == Some(own.as_str())
        })
        .await
        .expect("told of the removal");
    let user = presence
        .children()
        .find(|child| child.name() == "x" && child.ns().ends_with("#user"))
        .expect("the room's description");
    let codes = user
        .children()
        .filter(|child| child.name() == "status")
        .filter_map(|status| status.attr("code").map(str::to_owned))
        .collect();
    let reason = user
        .children()
        .find(|child| child.name() == "item")
        .and_then(|item| item.children().find(|child| child.name() == "reason"))
        .map(Element::text)
        .unwrap_or_default();
    (codes, reason)
}

#[tokio::test]
async fn a_host_whose_home_is_unlisted_is_taken_out_of_the_room_and_its_call() {
    let (visit, mut alice) = hosted(&[HOME]).await;
    grant(&mut alice, BOB, Affiliation::Admin).await;
    join_call(&mut alice, "host").await;
    let mut bob = bob_in_call(&visit).await;
    let mut carol = visit.visitor("carol").await;
    carol.join(ROOM, "carol").await;
    administer(
        &mut alice,
        ROOM,
        "moderator",
        &[give_role(CAROL, Role::Moderator)],
    )
    .await
    .expect("given");
    let mut dave = visit.visitor("dave").await;
    dave.join(ROOM, "dave").await;

    let complete = sweep_visitor_hosts_after(&visit.fixture.state, async {
        visit.reload(&owner_trusting(&[]));
    })
    .await;

    assert!(complete);
    leaves(&visit, &full_jid(&bob.0)).await;
    assert!(visit.in_call(&full_jid(&alice)), "the owner's own stay");
    for host in [&mut bob, &mut carol] {
        let (codes, reason) = removal(host).await;
        assert!(codes.contains(&"307".to_owned()), "{codes:?}");
        assert!(codes.contains(&"110".to_owned()), "{codes:?}");
        assert!(reason.contains("federation.trustedHomes"), "{reason}");
    }
    // A visitor without a standing stays, and hears no removal of its own.
    let info = discover(&mut dave.0, to_room(), DISCO_INFO_NS, None).await;
    result(info);

    // The affiliation is left as it is: it counts again with the home.
    assert_eq!(
        bound_standings(&visit.fixture.database).await,
        vec![(BOB.to_owned(), "admin".to_owned())]
    );
    visit.reload(&owner_trusting(&[HOME]));
    let seated = bob.join(ROOM, "bob").await;
    assert_eq!(role(&seated), Some("moderator"), "{seated:?}");
}

#[tokio::test]
async fn nobody_is_taken_out_while_the_home_stays_trusted() {
    let (visit, mut alice) = hosted(&[HOME]).await;
    grant(&mut alice, BOB, Affiliation::Owner).await;
    join_call(&mut alice, "host").await;
    let bob = bob_in_call(&visit).await;

    assert!(sweep_visitor_hosts_after(&visit.fixture.state, async {}).await);

    assert!(visit.in_call(&full_jid(&bob.0)));
    assert_eq!(bound_standings(&visit.fixture.database).await.len(), 1);
}

#[tokio::test]
async fn a_standing_bound_to_no_home_is_deleted() {
    let (visit, mut alice) = hosted(&[HOME]).await;
    grant(&mut alice, BOB, Affiliation::Owner).await;
    grant(&mut alice, "carol@other.example", Affiliation::Admin).await;
    grant(&mut alice, ALICE, Affiliation::Owner).await;
    // Bob's was written before standings were bound.
    {
        let guard = visit.fixture.database.guard().await.expect("database");
        guard
            .execute(
                "DELETE FROM visitor_standings WHERE account = 'bob@other.example'",
                (),
            )
            .await
            .expect("unbind");
    }

    assert!(sweep_visitor_hosts_after(&visit.fixture.state, async {}).await);

    let mut bob = visit.visitor("bob").await;
    let seated = bob.join(ROOM, "bob").await;
    assert_eq!(role(&seated), Some("participant"), "{seated:?}");
    let mut carol = visit.visitor("carol").await;
    let seated = carol.join(ROOM, "carol").await;
    assert_eq!(role(&seated), Some("moderator"), "{seated:?}");
    grant(&mut alice, "carol@other.example", Affiliation::None).await;
}

#[tokio::test]
async fn a_revoked_host_loses_the_commands_and_every_seat_is_cleared() {
    let (visit, mut alice) = hosted(&[HOME]).await;
    grant(&mut alice, BOB, Affiliation::Admin).await;
    join_call(&mut alice, "host").await;
    let mut bob = bob_in_call(&visit).await;
    grant(&mut alice, BOB, Affiliation::None).await;
    assert_error(
        set_lock(&mut bob.0, NS_CALL_LOCK).await,
        DefinedCondition::Forbidden,
    );
    assert!(
        visit.in_call(&full_jid(&bob.0)),
        "it stays as an ordinary visitor"
    );

    // Two devices of one account, both seated by the standing.
    grant(&mut alice, BOB, Affiliation::Admin).await;
    let mut second = Client(visit.fixture.authenticated_at(HOME, "bob").await);
    second.0.bind("tablet").await.expect("bind");
    second.join(ROOM, "bob").await;
    let complete = sweep_visitor_hosts_after(&visit.fixture.state, async {
        visit.reload(&owner_trusting(&[]));
    })
    .await;
    assert!(complete);
    leaves(&visit, &full_jid(&bob.0)).await;
    for device in [&mut bob, &mut second] {
        let (codes, reason) = removal(device).await;
        assert!(codes.contains(&"307".to_owned()), "{codes:?}");
        assert!(reason.contains("federation.trustedHomes"), "{reason}");
    }
}

/// The messages `client` is given from the room's archive; the condition of
/// a refusal.
async fn archive(client: &mut Client) -> Result<(), String> {
    let query = Element::builder("query", NS_MAM).build();
    let answer = client.iq("set", ROOM, "archive", query).await;
    match condition(&answer) {
        Some(refused) => Err(refused.to_owned()),
        None => Ok(()),
    }
}

/// What a void standing opens does not depend on whether the loaded room
/// lists its holder.
#[tokio::test]
async fn a_void_standing_opens_neither_the_room_nor_its_archive() {
    let (visit, _alice) = hosted(&[HOME]).await;
    store_room_standing(
        &visit.fixture.state,
        &ROOM.parse().expect("room"),
        &BOB.parse().expect("account"),
        Affiliation::Owner,
    )
    .await;

    let mut bob = visit.visitor("bob").await;
    assert_eq!(archive(&mut bob).await, Err("forbidden".to_owned()));
    let refused = bob.join(ROOM, "bob").await;
    assert_eq!(condition(&refused), Some("forbidden"), "{refused:?}");
    let mut carol = visit.visitor("carol").await;
    let seated = carol.join(ROOM, "carol").await;
    assert_eq!(condition(&seated), None, "the room is open: {seated:?}");
    assert_eq!(archive(&mut carol).await, Ok(()));
}

/// How many owner and admin grants `database` stores for `account`.
async fn stored_grants(database: &Database, account: &str) -> i64 {
    let guard = database.guard().await.expect("database");
    let mut rows = guard
        .query(
            "SELECT COUNT(*) FROM permission_tuples \
             WHERE subject_id = ?1 AND relation IN ('owner', 'admin')",
            [account],
        )
        .await
        .expect("grants");
    let row = rows.next().await.expect("row").expect("a count");
    row.get(0).expect("count")
}

async fn store_owner(visit: &Visit, account: &str) {
    store_room_standing(
        &visit.fixture.state,
        &ROOM.parse().expect("room"),
        &account.parse().expect("account"),
        Affiliation::Owner,
    )
    .await;
}

/// A deletion cannot be undone: only the unbound grant of a visitor goes.
#[tokio::test]
async fn the_clean_up_deletes_no_grant_of_an_administrator_or_of_another_server() {
    const EVE: &str = "eve@remote.example";
    let mut administered = owner_trusting(&[]);
    administered.admins = vec![CAROL.to_owned()];
    let visit = Visit::start(&administered).await;
    let _alice = visit.fixture.creator().await;
    for account in [BOB, CAROL, EVE, ALICE] {
        store_owner(&visit, account).await;
    }
    let database = &visit.fixture.database;

    assert!(sweep_visitor_hosts_after(&visit.fixture.state, async {}).await);
    assert_eq!(stored_grants(database, BOB).await, 0);
    for kept in [CAROL, EVE, ALICE] {
        assert!(stored_grants(database, kept).await > 0, "{kept}");
    }

    // Once the manifest no longer names it, it is a visitor like any other.
    let complete = sweep_visitor_hosts_after(&visit.fixture.state, async {
        visit.reload(&owner_trusting(&[]));
    })
    .await;
    assert!(complete);
    assert_eq!(stored_grants(database, CAROL).await, 0);
    assert!(stored_grants(database, EVE).await > 0);
}

/// The clean-up strikes such an account from the room before its seat is
/// looked at, so what that costs it in the call must end there too.
#[tokio::test]
async fn an_administrator_taken_off_the_manifest_leaves_a_members_only_room_and_its_call() {
    let mut administered = owner_trusting(&[HOME]);
    administered.admins = vec![BOB.to_owned()];
    let visit = Visit::start(&administered).await;
    let mut alice = Client(visit.fixture.creator_with_waiting_room_off().await);
    store_owner(&visit, BOB).await;
    let configured = alice.iq("set", ROOM, "private", members_only_form()).await;
    assert_eq!(configured.attr("type"), Some("result"), "{configured:?}");
    join_call(&mut alice.0, "host").await;
    let mut bob = bob_in_call(&visit).await;

    let complete = sweep_visitor_hosts_after(&visit.fixture.state, async {
        visit.reload(&owner_trusting(&[HOME]));
    })
    .await;

    assert!(complete);
    assert_eq!(stored_grants(&visit.fixture.database, BOB).await, 0);
    let (codes, _) = removal(&mut bob).await;
    assert!(codes.contains(&"321".to_owned()), "{codes:?}");
    leaves(&visit, &full_jid(&bob.0)).await;
    assert!(visit.in_call(&full_jid(&alice.0)), "the owner's own stay");
}

#[tokio::test]
async fn an_old_grant_goes_when_its_home_appears_after_the_start() {
    let (visit, _alice) = hosted(&[HOME]).await;
    let trusting = owner_trusting(&[HOME]);
    remove_tenant(&visit.fixture.state, HOME, &[trusting.clone(), third()]).await;
    store_owner(&visit, BOB).await;
    let database = &visit.fixture.database;

    let complete = sweep_visitor_hosts_after(&visit.fixture.state, async {
        assert!(stored_grants(database, BOB).await > 0, "no visitor yet");
        visit.reload(&trusting);
        serve_tenant(
            &visit.fixture.state,
            HOME,
            visit.home_database.clone(),
            Some(LineageUuid::new()),
        )
        .await;
    })
    .await;
    assert!(complete);
    assert_eq!(stored_grants(database, BOB).await, 0);
}

#[tokio::test]
async fn a_visitor_host_joins_a_locked_call_while_its_standing_counts() {
    let (visit, mut alice) = hosted(&[HOME]).await;
    grant(&mut alice, BOB, Affiliation::Admin).await;
    join_call(&mut alice, "host").await;
    result(set_lock(&mut alice, NS_CALL_LOCK).await);
    let mut bob = visit.visitor("bob").await;
    bob.join(ROOM, "bob").await;
    let mut carol = visit.visitor("carol").await;
    carol.join(ROOM, "carol").await;

    let answer = join_call_response(&mut carol.0, "locked").await;
    assert!(token(&answer).is_none(), "{answer:?}");
    visit.reload(&owner_trusting(&[]));
    let answer = join_call_response(&mut bob.0, "void").await;
    assert!(token(&answer).is_none(), "{answer:?}");
    visit.reload(&owner_trusting(&[HOME]));
    let answer = join_call_response(&mut bob.0, "host").await;
    assert!(token(&answer).is_some(), "{answer:?}");
}

/// The connection was lost when the home was unlisted: what the session
/// comes back to is what every other one of the account has.
#[tokio::test]
async fn a_session_that_resumes_after_the_change_hosts_nothing() {
    let (visit, mut alice) = hosted(&[HOME]).await;
    grant(&mut alice, BOB, Affiliation::Admin).await;
    join_call(&mut alice, "host").await;
    let mut bob = bob_in_call(&visit).await;
    let jid = full_jid(&bob.0);
    let previd = resumable(&mut bob, "60").await;
    lose(&visit, bob).await;

    let complete = sweep_visitor_hosts_after(&visit.fixture.state, async {
        visit.reload(&owner_trusting(&[]));
    })
    .await;
    assert!(complete);
    leaves(&visit, &jid).await;

    let mut bob = Client(visit.fixture.authenticated_at(HOME, "bob").await);
    let resume = [
        "<resume xmlns='",
        NS_SM,
        "' previd='",
        previd.as_str(),
        "' h='0'/>",
    ]
    .concat();
    bob.send(resume.parse().expect("a resume request")).await;
    let resumed = bob
        .receives(ARRIVES, |stanza| {
            stanza.is("resumed", NS_SM) || stanza.is("failed", NS_SM)
        })
        .await
        .expect("an answer to <resume/>");
    assert!(resumed.is("resumed", NS_SM), "{resumed:?}");
    assert!(!visit.in_call(&jid));
    refused_with(set_lock(&mut bob.0, NS_CALL_LOCK).await);
    let refused = bob.join(ROOM, "bob").await;
    assert_eq!(condition(&refused), Some("forbidden"), "{refused:?}");
}

/// What a visitor is answered does not tell a room it may not see from one
/// that does not exist.
#[tokio::test]
async fn a_hidden_rooms_commands_are_those_of_no_room() {
    let (visit, mut alice) = hosted(&[]).await;
    let mut bob = visit.visitor("bob").await;
    let members_only = Iq::Set {
        from: None,
        to: Some(to_room()),
        id: "members-only".to_owned(),
        payload: members_only_form(),
    };
    result(round_trip(&mut alice, members_only).await);

    let mut answers = Vec::new();
    for room in [ROOM, "nothing@muc.example.com"] {
        let room: jid::Jid = room.parse().expect("room");
        let list = discover(&mut bob.0, room.clone(), DISCO_ITEMS_NS, Some(NS_COMMANDS)).await;
        let node = discover(&mut bob.0, room, DISCO_INFO_NS, Some(NS_CALL_LOCK)).await;
        answers.push([list, node].map(|answer| {
            let error = refused_with(answer);
            (error.defined_condition.clone(), text(&error).to_owned())
        }));
    }
    assert_eq!(answers[0], answers[1]);
}
