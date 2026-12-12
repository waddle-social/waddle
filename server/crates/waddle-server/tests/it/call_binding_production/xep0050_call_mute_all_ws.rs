//! XEP-0050 discovery and execution of the room's host mute command.

use jid::Jid;
use minidom::Element;
use waddle_server::audit_trail::AuditActor;
use waddle_sfu::{CallId, Identity};
use waddle_ws_test_support::iq::round_trip;
use waddle_ws_test_support::WsXmppClient;
use waddle_xmpp::xep::xep0004::ToElement;
use waddle_xmpp::xep::xep0050::{Command, NS_COMMANDS};
use xmpp_parsers::iq::Iq;
use xmpp_parsers::stanza_error::DefinedCondition;

use super::participant_notices::{full_jid, join_call, join_room, room, Fixture};
use super::{call_id, manifest, member, provider};

const MUTE_ALL: &str = "urn:waddle:call:mute-all:0";
const DISCO_ITEMS: &str = "http://jabber.org/protocol/disco#items";
const DISCO_INFO: &str = "http://jabber.org/protocol/disco#info";

async fn discover(client: &mut WsXmppClient, to: Jid, namespace: &str, node: Option<&str>) -> Iq {
    let query = Element::builder("query", namespace);
    let query = if let Some(node) = node {
        query.attr(minidom::rxml::xml_ncname!("node").to_owned(), node)
    } else {
        query
    };
    round_trip(
        client,
        Iq::Get {
            from: None,
            to: Some(to),
            id: "discover-call-command".to_owned(),
            payload: query.build(),
        },
    )
    .await
}

pub(super) async fn execute(client: &mut WsXmppClient, to: Jid) -> Iq {
    round_trip(
        client,
        Iq::Set {
            from: None,
            to: Some(to),
            id: "mute-all".to_owned(),
            payload: Command::new(MUTE_ALL).to_element(),
        },
    )
    .await
}

fn assert_error(reply: Iq, expected: DefinedCondition) {
    let Iq::Error { error, .. } = reply else {
        panic!("expected {expected:?}, received {reply:?}");
    };
    assert_eq!(error.defined_condition, expected);
}

#[tokio::test]
async fn mute_all_is_offered_only_to_live_room_moderators() {
    let mut tenant = manifest(true);
    tenant.admins.push("tenant-owner@example.com".to_owned());
    let (descriptor, shared, _) = provider();
    let fixture = Fixture::with_provider(&tenant, descriptor, shared).await;
    let mut alice = fixture.creator().await;
    let mut bob = fixture.client("bob").await;
    let mut owner = fixture.client("tenant-owner").await;
    join_room(&mut bob, "bob").await;
    let target = Jid::from(room());

    let direct_call = call_id("mute-all-direct");
    let (_, authority) = fixture.manager.authorities().await.remove(0);
    let alice_jid = full_jid(&alice);
    authority
        .bind_authorized_with_actor(
            &direct_call,
            waddle_server::time::now_ms(),
            &[
                Identity::from_jid(alice_jid.clone()),
                Identity::from_jid(full_jid(&bob)),
            ],
            &AuditActor::Participant(member(&alice_jid, None)),
            None,
        )
        .await
        .expect("active direct call");
    assert_error(
        execute(&mut alice, target.clone()).await,
        DefinedCondition::ItemNotFound,
    );

    join_call(&mut alice, "mute-all-room").await;
    let room_call = CallId::try_new(room().as_str()).expect("room call ID");
    assert!(fixture
        .manager
        .resolve_existing(&room_call)
        .await
        .expect("resolve call")
        .is_some());
    let root_info = discover(&mut alice, target.clone(), DISCO_INFO, None).await;
    let Iq::Result {
        payload: Some(root_info),
        ..
    } = root_info
    else {
        panic!("expected root room info, got {root_info:?}");
    };
    assert!(root_info
        .children()
        .any(|feature| feature.attr("var") == Some(NS_COMMANDS)));
    let items = discover(&mut alice, target.clone(), DISCO_ITEMS, Some(NS_COMMANDS)).await;
    let Iq::Result {
        payload: Some(items),
        ..
    } = items
    else {
        panic!("expected room command items, got {items:?}");
    };
    assert!(items
        .children()
        .any(|item| item.attr("node") == Some(MUTE_ALL)));
    let info = discover(&mut alice, target.clone(), DISCO_INFO, Some(MUTE_ALL)).await;
    let Iq::Result {
        payload: Some(info),
        ..
    } = info
    else {
        panic!("expected room command info, got {info:?}");
    };
    assert_eq!(info.attr("node"), Some(MUTE_ALL));
    assert!(info
        .children()
        .any(|identity| identity.attr("type") == Some("command-node")));

    // A direct call's own account and server expose no room command.
    let account = Jid::from(alice_jid.to_bare());
    assert_error(
        discover(&mut alice, account, DISCO_INFO, Some(MUTE_ALL)).await,
        DefinedCondition::ItemNotFound,
    );
    assert_error(
        execute(&mut alice, "example.com".parse().expect("server JID")).await,
        DefinedCondition::ItemNotFound,
    );

    for non_moderator in [&mut bob, &mut owner] {
        assert_error(
            discover(
                non_moderator,
                target.clone(),
                DISCO_ITEMS,
                Some(NS_COMMANDS),
            )
            .await,
            DefinedCondition::ItemNotFound,
        );
        assert_error(
            discover(non_moderator, target.clone(), DISCO_INFO, Some(MUTE_ALL)).await,
            DefinedCondition::Forbidden,
        );
        assert_error(
            execute(non_moderator, target.clone()).await,
            DefinedCondition::Forbidden,
        );
    }
    assert_error(
        execute(
            &mut alice,
            "notices@muc.example.com/alice"
                .parse()
                .expect("occupant JID"),
        )
        .await,
        DefinedCondition::ItemNotFound,
    );
}
