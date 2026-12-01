//! The writer fence and the sink admission of an enrolled host-grant scope
//! (ADR-0020 D5, D8; gates G11, G12, G14, G16), outside room-manifest
//! acceptance.
//!
//! A room an enrolled scope manages is decided from its canonical grants
//! on every surface: joins, archive reads, room discovery, administration,
//! owner configuration and destruction, mediated invitations, PubSub on the
//! scope's Space node, the planner's durable membership and the legacy
//! permission reads, the room's private event workspace
//! (`event_workspace`), and the protected effects of `sinks`. Legacy tuples,
//! durable room affiliations, PubSub affiliations, Space membership and the
//! room actor's own affiliation list and roles admit nothing there.
//! Bootstrap and repair writers never lift a ban and never write a
//! privileged grant for an account outside the served domain and the
//! trusted homes they are given.
//!
//! The WebSocket cases drive the production router over a loopback socket
//! against a state on the fixture's PostgreSQL database, wired as a
//! PostgreSQL deployment is: its permission actor is fenced by the store and
//! shares the enrolled set with the host-grant gate. The relationships a
//! stale mirror or an older binary would have left are written with a
//! separate unfenced actor. The other cases call the fenced writers and
//! readers directly. They need PostgreSQL only; a lane that sets
//! `WADDLE_TEST_REQUIRE_POSTGRES=1` fails them without it. The fixture
//! activates the scope in place of a verified projection, as the other SQL
//! admission suites do, and attaches the replica without the
//! runtime-privilege check, since its login owns the schema.
#![cfg(feature = "test-support")]

// The shared host-grant fixture serves several suites; this one uses a subset.
#[allow(dead_code)]
#[path = "host_grant_support/mod.rs"]
mod host_grant_support;
// The shared ingress fixture serves several suites; this one uses a subset.
#[allow(dead_code)]
#[path = "ingress_support.rs"]
mod ingress_support;
#[path = "ws_loopback_support/mod.rs"]
mod ws_loopback_support;

#[path = "host_grant_fence_cases/event_workspace.rs"]
mod event_workspace;
#[path = "host_grant_fence_cases/sinks.rs"]
mod sinks;

use std::sync::Arc;
use std::time::Duration;

use host_grant_support::{bare, issuance_policy, served, GrantFixture, OWNER, PEER, SENDER};
use jid::BareJid;
use kameo::actor::{ActorRef, Spawn};
use waddle_server::db::{DatabaseConfig, DatabasePool, PoolConfig};
use waddle_server::ingress::IngressAuthority;
use waddle_server::permissions::host_grant::{
    HostGrantAttachment, HostGrantGate, RestoreEpoch, RoomAffiliation, RoomGate,
};
use waddle_server::permissions::{
    CheckPermission, ListRelations, ListSubjects, Object, ObjectType, Permission, PermissionActor,
    Relation, Subject, Tuple, WriteTuple,
};
use waddle_server::pubsub::DatabasePubSubStorage;
use waddle_server::spaces_pubsub_seed::{
    seed_owner_on_all_nodes, seed_owners_on_node, OwnerSeedOutcome, OwnerSeedPolicy,
};
use waddle_server::test_support::{
    websocket_state_with_host_grant_fence_and_tenants, PermissionDurableMembershipSource,
};
use waddle_ws_test_support::iq::round_trip;
use waddle_ws_test_support::stanza::{
    get, is_error, is_result, pubsub_items, pubsub_publish, pubsub_subscribe, set,
};
use waddle_ws_test_support::WsXmppClient;
use waddle_xmpp::muc::affiliation::DurableMembershipSource;
use waddle_xmpp::muc::room_actor::ChangeAffiliation;
use waddle_xmpp::muc::room_registry_actor::GetRoom;
use waddle_xmpp::pubsub::{Affiliation, InMemoryPubSubStorage, PubSubStorage};
use ws_loopback_support::Loopback;
use xmpp_parsers::minidom::Element;
use xmpp_parsers::stanza_error::DefinedCondition;

/// An account of the served domain that holds no grant in the room.
const CAROL: &str = "carol@example.com";
/// An account of a home that is not a trusted home.
const REMOTE: &str = "eve@remote.example";
/// The test state's MUC service.
const MUC: &str = "muc.example.com";
/// The test state's Spaces service.
const SPACES: &str = "spaces.example.com";
const NS_MUC: &str = "http://jabber.org/protocol/muc";
const NS_MUC_ADMIN: &str = "http://jabber.org/protocol/muc#admin";
const NS_MUC_OWNER: &str = "http://jabber.org/protocol/muc#owner";
const NS_MUC_USER: &str = "http://jabber.org/protocol/muc#user";
const NS_MAM: &str = "urn:xmpp:mam:2";
const NS_DISCO_INFO: &str = "http://jabber.org/protocol/disco#info";
const MUC_MEMBERSONLY: &str = "muc_membersonly";

/// The fixture scope's room served over a loopback socket.
struct ManagedRoom {
    grants: GrantFixture,
    server: Loopback,
    /// The replica's ingress authority, whose attachment gate the state's
    /// host-grant gate is bound to.
    authority: Arc<IngressAuthority>,
    /// A permission actor without the host-grant fence, standing in for a
    /// stale mirror or an older binary: it writes and reads the legacy
    /// relationships the fenced actor refuses.
    legacy: ActorRef<PermissionActor>,
}

impl ManagedRoom {
    fn room(&self) -> &BareJid {
        &self.grants.scope.room
    }

    fn channel(&self) -> Object {
        Object::new(ObjectType::Channel, self.grants.scope.channel_id.as_str())
    }

    /// Reload the replica's enrolled set after the fixture enrolled
    /// another scope.
    async fn refresh_enrolled(&self) {
        self.server
            .state
            .deps
            .app_state
            .host_grants
            .enrolled()
            .refresh()
            .await
            .expect("enrolled set refresh");
    }

    /// Hand `account` every legacy grant the room's legacy stores can hold:
    /// a channel owner and member relationship and a parent Space
    /// membership. None of them admits anything in a managed room.
    async fn legacy_grants(&self, account: &str) {
        for relation in ["owner", "member"] {
            self.legacy
                .ask(WriteTuple {
                    tuple: Tuple::new(
                        self.channel(),
                        Relation::new(relation),
                        Subject::user(account),
                    ),
                })
                .await
                .expect("legacy channel relationship");
        }
        self.legacy
            .ask(WriteTuple {
                tuple: Tuple::new(
                    Object::new(ObjectType::Space, self.grants.scope.space_node.as_str()),
                    Relation::new("member"),
                    Subject::user(account),
                ),
            })
            .await
            .expect("legacy Space membership");
    }

    /// Give `account` an affiliation in the room actor's own list, the
    /// mirror an earlier join or administration could have left.
    async fn mirror_affiliation(&self, account: &str, affiliation: waddle_xmpp::Affiliation) {
        let room = self
            .server
            .state
            .deps
            .protocol
            .room_registry
            .ask(GetRoom {
                room_jid: self.room().clone(),
            })
            .await
            .expect("room lookup")
            .expect("room actor");
        room.ask(ChangeAffiliation {
            jid: bare(account),
            affiliation,
        })
        .await
        .expect("mirror affiliation");
    }

    /// The legacy channel relationships the room's channel holds for
    /// `account`, read without the host-grant fence.
    async fn legacy_relations(&self, account: &str) -> Vec<String> {
        self.legacy
            .ask(ListRelations {
                subject: Subject::user(account),
                object: self.channel(),
            })
            .await
            .expect("legacy relationships")
            .into_iter()
            .map(|relation| relation.name)
            .collect()
    }

    async fn close(self) {
        drop(self.server);
        self.grants.close().await;
    }
}

fn presence_join(room: &BareJid, nick: &str) -> String {
    String::from(
        &Element::builder("presence", "jabber:client")
            .attr(
                minidom::rxml::xml_ncname!("to").to_owned(),
                format!("{room}/{nick}"),
            )
            .append(Element::builder("x", NS_MUC).build())
            .build(),
    )
}

/// Join `room` as `nick` and return the first presence the room sends
/// from that occupant address: the self-presence or the join error.
async fn join(client: &mut WsXmppClient, room: &BareJid, nick: &str) -> Element {
    client
        .send(&presence_join(room, nick))
        .await
        .expect("send join");
    let occupant = format!("{room}/{nick}");
    let frame = client
        .recv_matching(|frame| {
            frame.parse::<Element>().is_ok_and(|element| {
                element.name() == "presence" && element.attr("from") == Some(occupant.as_str())
            })
        })
        .await
        .expect("join presence");
    frame.parse().expect("presence XML")
}

/// The defined condition of a presence or message error, if it is one.
fn error_condition(stanza: &Element) -> Option<String> {
    if stanza.attr("type") != Some("error") {
        return None;
    }
    stanza
        .children()
        .find(|child| child.name() == "error")
        .and_then(|error| error.children().next())
        .map(|condition| condition.name().to_owned())
}

fn admin_item(affiliation: &str, jid: &str) -> Element {
    Element::builder("query", NS_MUC_ADMIN)
        .append(
            Element::builder("item", NS_MUC_ADMIN)
                .attr(
                    minidom::rxml::xml_ncname!("affiliation").to_owned(),
                    affiliation,
                )
                .attr(minidom::rxml::xml_ncname!("jid").to_owned(), jid)
                .build(),
        )
        .build()
}

fn disco_info() -> Element {
    Element::builder("query", NS_DISCO_INFO).build()
}

/// The reserved-nick discovery of XEP-0045 §7.12.
fn reserved_nick_query() -> Element {
    Element::builder("query", NS_DISCO_INFO)
        .attr(
            minidom::rxml::xml_ncname!("node").to_owned(),
            "x-roomuser-item",
        )
        .build()
}

fn mam_query(id: &str) -> Element {
    Element::builder("query", NS_MAM)
        .attr(minidom::rxml::xml_ncname!("queryid").to_owned(), id)
        .build()
}

fn owner_query() -> Element {
    Element::builder("query", NS_MUC_OWNER).build()
}

fn owner_destroy() -> Element {
    Element::builder("query", NS_MUC_OWNER)
        .append(Element::builder("destroy", NS_MUC_OWNER).build())
        .build()
}

fn advertises(reply: &xmpp_parsers::iq::Iq, feature: &str) -> bool {
    match reply {
        xmpp_parsers::iq::Iq::Result {
            payload: Some(query),
            ..
        } => query
            .children()
            .any(|child| child.name() == "feature" && child.attr("var") == Some(feature)),
        _ => false,
    }
}

#[tokio::test]
async fn legacy_reads_of_an_enrolled_channel_or_space_answer_nothing() {
    let Some(fixture) = GrantFixture::active("hg_fence_reads").await else {
        return;
    };
    let db = Arc::new(fixture.ingress.db.clone());
    let channel = Object::new(ObjectType::Channel, fixture.scope.channel_id.as_str());
    let space = Object::new(ObjectType::Space, fixture.scope.space_node.as_str());
    let other = Object::new(ObjectType::Channel, "unmanaged-room");

    // Relationships a stale mirror or an old binary left behind.
    let unguarded = PermissionActor::spawn(PermissionActor::new_for_tests(Arc::clone(&db)));
    for object in [&channel, &space, &other] {
        unguarded
            .ask(WriteTuple {
                tuple: Tuple::new(
                    object.clone(),
                    Relation::new("member"),
                    Subject::user(CAROL),
                ),
            })
            .await
            .expect("legacy relationship");
    }
    let guarded = PermissionActor::spawn(
        PermissionActor::new_for_tests(db)
            .with_tenant_resolver(waddle_server::test_support::host_grant_tenant_resolver(&[
                "other.example.com",
            ]))
            .with_host_grant_store(fixture.store.clone()),
    );
    for object in [&channel, &space] {
        let check = guarded
            .ask(CheckPermission {
                subject: Subject::user(CAROL),
                permission: Permission::Member,
                object: object.clone(),
            })
            .await
            .expect("check");
        assert!(
            !check.allowed,
            "a legacy check of an enrolled object answered"
        );
        let relations = guarded
            .ask(ListRelations {
                subject: Subject::user(CAROL),
                object: object.clone(),
            })
            .await
            .expect("relations");
        assert!(relations.is_empty());
        let subjects = guarded
            .ask(ListSubjects {
                object: object.clone(),
                relation: Relation::new("member"),
            })
            .await
            .expect("subjects");
        assert!(subjects.is_empty());
    }
    // A room no scope manages keeps its legacy answers.
    let check = guarded
        .ask(CheckPermission {
            subject: Subject::user(CAROL),
            permission: Permission::Member,
            object: other,
        })
        .await
        .expect("check");
    assert!(check.allowed);
    fixture.close().await;
}

#[tokio::test]
async fn owner_reseed_keeps_bans_skips_enrolled_spaces_and_refuses_remote_accounts() {
    let Some(fixture) = GrantFixture::active("hg_fence_reseed").await else {
        return;
    };
    let gate = HostGrantGate::new(fixture.ingress.db.clone());
    let spaces: BareJid = SPACES.parse().expect("Spaces service");
    let enrolled = fixture.scope.space_node.clone();
    let banned = bare("mallory@example.com");
    let owner = bare(OWNER);
    let remote = bare(REMOTE);
    let trusted = bare("frank@trusted.example");

    let sql = DatabasePubSubStorage::open(None)
        .await
        .expect("SQL PubSub storage");
    let stores: [Arc<dyn PubSubStorage>; 2] =
        [Arc::new(InMemoryPubSubStorage::new()), Arc::new(sql)];
    for storage in stores {
        for node in ["plain", enrolled.as_str()] {
            storage
                .get_or_create_node(&spaces, node)
                .await
                .expect("Space node");
        }
        storage
            .set_affiliation(&spaces, "plain", &banned, Affiliation::Outcast)
            .await
            .expect("ban");

        let issuance = issuance_policy(&[]);
        let policy = OwnerSeedPolicy {
            issuance: &issuance,
            host_grants: &gate,
        };
        let outcomes = seed_owners_on_node(
            &storage,
            &spaces,
            "plain",
            &[
                banned.clone(),
                owner.clone(),
                remote.clone(),
                trusted.clone(),
            ],
            policy,
        )
        .await;
        assert_eq!(
            outcomes,
            vec![
                OwnerSeedOutcome::KeptOutcast,
                OwnerSeedOutcome::Seeded,
                OwnerSeedOutcome::RefusedSubject,
                OwnerSeedOutcome::RefusedSubject,
            ]
        );
        assert_eq!(
            storage
                .affiliation(&spaces, "plain", &banned)
                .await
                .expect("read"),
            Affiliation::Outcast
        );
        assert_eq!(
            storage
                .affiliation(&spaces, "plain", &remote)
                .await
                .expect("read"),
            Affiliation::None
        );

        // The Space node of an enrolled scope is never seeded.
        let outcomes = seed_owners_on_node(
            &storage,
            &spaces,
            &enrolled,
            std::slice::from_ref(&owner),
            policy,
        )
        .await;
        assert_eq!(outcomes, vec![OwnerSeedOutcome::RefusedNode]);
        assert_eq!(
            storage
                .affiliation(&spaces, &enrolled, &owner)
                .await
                .expect("read"),
            Affiliation::None
        );
        let outcomes = seed_owner_on_all_nodes(&storage, &spaces, &banned, policy)
            .await
            .expect("seed every node");
        assert!(!outcomes.contains(&OwnerSeedOutcome::Seeded));

        // A trusted home the seed is given may hold a privileged grant.
        let with_home = issuance_policy(&["trusted.example"]);
        let outcomes = seed_owners_on_node(
            &storage,
            &spaces,
            "plain",
            std::slice::from_ref(&trusted),
            OwnerSeedPolicy {
                issuance: &with_home,
                host_grants: &gate,
            },
        )
        .await;
        assert_eq!(outcomes, vec![OwnerSeedOutcome::Seeded]);
    }
    fixture.close().await;
}
