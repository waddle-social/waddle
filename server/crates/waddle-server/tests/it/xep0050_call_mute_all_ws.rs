//! XEP-0050 discovery and execution of room call host controls.
#![cfg(feature = "test-support")]

use jid::Jid;
use minidom::Element;
use waddle_server::audit_trail::AuditActor;
use waddle_sfu::{CallId, Identity};
use waddle_ws_test_support::iq::round_trip;
use waddle_ws_test_support::WsXmppClient;
use waddle_xmpp::admin::{NS_CALL_LOCK, NS_CALL_MUTE_ALL, NS_CALL_REMOVE, NS_CALL_UNLOCK};
use waddle_xmpp::ns::JABBER_CLIENT;
use waddle_xmpp::xep::xep0004::{FromElement, ToElement, NS_DATA_FORMS};
use waddle_xmpp::xep::xep0050::{Command, Status, NS_COMMANDS};
use waddle_xmpp_core::disco::info::DISCO_INFO_NS;
use waddle_xmpp_core::disco::items::DISCO_ITEMS_NS;
use waddle_xmpp_core::waddle_call_notice::NoticePayload;
use xmpp_parsers::iq::Iq;
use xmpp_parsers::stanza_error::DefinedCondition;

use crate::call_binding_production::participant_notices::{
    full_jid, join_call, join_call_response, join_room, room, Fixture,
};
use crate::call_binding_production::{call_id, manifest, member};

pub(crate) async fn discover(
    client: &mut WsXmppClient,
    to: Jid,
    namespace: &str,
    node: Option<&str>,
) -> Iq {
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

pub(crate) async fn execute(client: &mut WsXmppClient, to: Jid) -> Iq {
    round_trip(
        client,
        Iq::Set {
            from: None,
            to: Some(to),
            id: "mute-all".to_owned(),
            payload: Command::new(NS_CALL_MUTE_ALL).to_element(),
        },
    )
    .await
}

pub(crate) fn assert_error(reply: Iq, expected: DefinedCondition) {
    let Iq::Error { error, .. } = reply else {
        panic!("expected {expected:?}, received {reply:?}");
    };
    assert_eq!(error.defined_condition, expected);
}

#[tokio::test]
async fn mute_all_is_offered_only_to_live_room_moderators() {
    let mut tenant = manifest(true);
    tenant.admins.push("tenant-owner@example.com".to_owned());
    let fixture = Fixture::with_tenant(&tenant).await;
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

    let root_info = discover(&mut alice, target.clone(), DISCO_INFO_NS, None).await;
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

    join_call(&mut alice, "mute-all-room").await;
    let room_call = CallId::try_new(room().as_str()).expect("room call ID");
    assert!(fixture
        .manager
        .resolve_existing(&room_call)
        .await
        .expect("resolve call")
        .is_some());
    let items = discover(
        &mut alice,
        target.clone(),
        DISCO_ITEMS_NS,
        Some(NS_COMMANDS),
    )
    .await;
    let Iq::Result {
        payload: Some(items),
        ..
    } = items
    else {
        panic!("expected room command items, got {items:?}");
    };
    assert!(items
        .children()
        .any(|item| item.attr("node") == Some(NS_CALL_MUTE_ALL)));
    assert!(items
        .children()
        .any(|item| item.attr("node") == Some(NS_CALL_REMOVE)));
    let remove_info = discover(
        &mut alice,
        target.clone(),
        DISCO_INFO_NS,
        Some(NS_CALL_REMOVE),
    )
    .await;
    let Iq::Result {
        payload: Some(remove_info),
        ..
    } = remove_info
    else {
        panic!("expected removal command info, got {remove_info:?}");
    };
    assert!(remove_info
        .children()
        .any(|feature| feature.attr("var") == Some(NS_DATA_FORMS)));
    let info = discover(
        &mut alice,
        target.clone(),
        DISCO_INFO_NS,
        Some(NS_CALL_MUTE_ALL),
    )
    .await;
    let Iq::Result {
        payload: Some(info),
        ..
    } = info
    else {
        panic!("expected room command info, got {info:?}");
    };
    assert_eq!(info.attr("node"), Some(NS_CALL_MUTE_ALL));
    assert!(info
        .children()
        .any(|identity| identity.attr("type") == Some("command-node")));
    assert!(!info
        .children()
        .any(|feature| feature.attr("var") == Some(NS_DATA_FORMS)));

    // A direct call's own account and server expose no room command.
    let account = Jid::from(alice_jid.to_bare());
    assert_error(
        discover(&mut alice, account, DISCO_INFO_NS, Some(NS_CALL_MUTE_ALL)).await,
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
                DISCO_ITEMS_NS,
                Some(NS_COMMANDS),
            )
            .await,
            DefinedCondition::ItemNotFound,
        );
        assert_error(
            discover(
                non_moderator,
                target.clone(),
                DISCO_INFO_NS,
                Some(NS_CALL_MUTE_ALL),
            )
            .await,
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

#[tokio::test]
async fn a_non_member_cannot_detect_a_live_call_in_a_members_only_room() {
    use waddle_xmpp::muc::{MUC_ROOMCONFIG_NS, NS_MUC_OWNER};
    use waddle_xmpp::xep::xep0004::{DataForm, Field, FormType};

    let fixture = Fixture::with_tenant(&manifest(true)).await;
    let mut alice = fixture.creator().await;
    let mut outsider = fixture.client("outsider").await;
    let target = Jid::from(room());
    let form = DataForm::new(FormType::Submit)
        .add_field(Field::form_type(MUC_ROOMCONFIG_NS))
        .add_field(Field::boolean("muc#roomconfig_membersonly", true));
    let configured = round_trip(
        &mut alice,
        Iq::Set {
            from: None,
            to: Some(target.clone()),
            id: "make-members-only".to_owned(),
            payload: Element::builder("query", NS_MUC_OWNER)
                .append(form.to_element())
                .build(),
        },
    )
    .await;
    assert!(matches!(configured, Iq::Result { .. }), "{configured:?}");

    for active in [false, true] {
        if active {
            join_call(&mut alice, "members-only-call").await;
        }
        for (ns, node) in [
            (DISCO_INFO_NS, NS_CALL_MUTE_ALL),
            (DISCO_ITEMS_NS, NS_COMMANDS),
        ] {
            assert_error(
                discover(&mut outsider, target.clone(), ns, Some(node)).await,
                DefinedCondition::ItemNotFound,
            );
        }
        assert_error(
            execute(&mut outsider, target.clone()).await,
            DefinedCondition::ItemNotFound,
        );
    }
}

pub(crate) async fn set_lock(client: &mut WsXmppClient, node: &str) -> Iq {
    round_trip(
        client,
        Iq::Set {
            from: None,
            to: Some(room().into()),
            id: "set-lock".to_owned(),
            payload: Command::new(node).to_element(),
        },
    )
    .await
}

#[tokio::test]
async fn live_moderators_discover_only_the_applicable_lock_command() {
    let fixture = Fixture::with_tenant(&manifest(true)).await;
    let mut alice = fixture.creator().await;
    let mut bob = fixture.client("bob").await;
    join_room(&mut bob, "bob").await;
    assert_error(
        set_lock(&mut alice, NS_CALL_LOCK).await,
        DefinedCondition::ItemNotFound,
    );
    join_call(&mut alice, "start-room-call").await;

    for (node, opposite) in [
        (NS_CALL_LOCK, NS_CALL_UNLOCK),
        (NS_CALL_UNLOCK, NS_CALL_LOCK),
    ] {
        let Iq::Result {
            payload: Some(items),
            ..
        } = discover(&mut alice, room().into(), DISCO_ITEMS_NS, Some(NS_COMMANDS)).await
        else {
            panic!("expected command list")
        };
        assert!(
            items.children().any(|item| item.attr("node") == Some(node)),
            "{items:?}"
        );
        assert!(!items
            .children()
            .any(|item| item.attr("node") == Some(opposite)));
        assert_error(set_lock(&mut bob, node).await, DefinedCondition::Forbidden);
        assert_error(
            set_lock(&mut alice, opposite).await,
            DefinedCondition::ItemNotFound,
        );
        let Iq::Result {
            payload: Some(payload),
            ..
        } = set_lock(&mut alice, node).await
        else {
            panic!("expected a single-stage result")
        };
        let response = Command::from_element(&payload).expect("lock command");
        assert_eq!(response.node, node);
        assert_eq!(response.status, Some(Status::Completed));
        assert!(response.form.is_none());
        if node == NS_CALL_LOCK {
            let frames = join_call_response(&mut bob, "locked-join").await;
            assert!(
                frames.last().is_some_and(
                    |frame| frame.contains("forbidden") && frame.contains("locked this call")
                ),
                "{frames:?}"
            );
            let notice = frames
                .iter()
                .filter_map(|frame| frame.parse::<Element>().ok())
                .find(|message| {
                    message
                        .get_child("body", JABBER_CLIENT)
                        .is_some_and(|body| body.text().contains("locked this call"))
                })
                .expect("personal notice before refusal");
            assert_eq!(notice.attr("from"), Some(room().as_str()));
            assert_eq!(notice.attr("to"), Some(full_jid(&bob).as_str()));
            let payload = NoticePayload::from_message(&notice).expect("structured refusal");
            assert_eq!(payload.code.as_str(), "call-locked");
            assert_eq!(payload.values.len(), 1);
            assert_eq!(payload.values[0].name.as_str(), "sid");
            assert_eq!(payload.values[0].value.as_str(), "locked-join");
            join_call(&mut alice, "host-reconnect").await;
        }
    }
    join_call(&mut bob, "after-unlock").await;
}
