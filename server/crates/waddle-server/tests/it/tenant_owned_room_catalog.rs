//! The room catalog of a tenant with a database of its own (ADR-0022) is on
//! that database: what an owner saves there is what a restarted server
//! serves, lists and discovers, and a destroyed room leaves nothing behind.
//!
//! - XEP-0045 §10.2: an owner's configuration change outlives the process.
//! - XEP-0045 §6.4: disco#info of a room no process has loaded describes it
//!   as its owner configured it.
//! - XEP-0045 §6.3 and XEP-0433: a public room is listed and found.
//! - XEP-0045 §7.8.2: the decline of an invitation reaches the inviter.
//! - XEP-0045 §10.9: a room created after another of its name was destroyed
//!   is a new room, with neither its settings, its password nor its
//!   invitations.
#![cfg(feature = "test-support")]

/// An attribute name for an element builder.
macro_rules! attr {
    ($name:literal) => {
        minidom::rxml::xml_ncname!($name).to_owned()
    };
}

use std::path::Path;

use minidom::Element;
use waddle_server::test_support::make_server_owner;
use waddle_xmpp::xep::xep0004::{DataForm, Field, FieldType, FormType, ToElement};

use crate::co_hosted_tenant_federation::{
    account_db, disco_info, disco_items, features, item_jids, owner_form, statuses, Client, Server,
    ARRIVES,
};
use crate::tenant_owned_support::{open_own_databases_in, rows, TENANT, TENANT_HOST};

const NS_MUC_OWNER: &str = "http://jabber.org/protocol/muc#owner";
const NS_MUC_USER: &str = "http://jabber.org/protocol/muc#user";
const NS_SEARCH: &str = "urn:xmpp:channel-search:0:search";
pub(crate) const ROOM: &str = "lab@muc.rawkode.chat";
const MUC_SERVICE: &str = "muc.rawkode.chat";
/// What the owner of [`ROOM`] makes of it.
const LABORATORY: &[(&str, &str)] = &[
    ("muc#roomconfig_roomname", "Laboratory"),
    ("muc#roomconfig_passwordprotectedroom", "1"),
    ("muc#roomconfig_roomsecret", "cauldronburn"),
];

/// The three-tenant server with `TENANT` on its database in `data`. Every
/// call is a new process as far as the rooms go: no room is loaded, and the
/// deployment's own database is new and empty.
pub(crate) async fn serve(data: &Path) -> Server {
    let server = Server::hosting().await;
    open_own_databases_in(&server.state, &[TENANT], data).await;
    server
}

/// The tenant's administrator, who may own its rooms.
pub(crate) async fn admin(server: &Server) -> Client {
    make_server_owner(&server.state, &format!("admin@{TENANT}")).await;
    server.client(TENANT_HOST, TENANT, "admin", "desk").await
}

pub(crate) async fn configure(owner: &mut Client, fields: &[(&str, &str)]) {
    let saved = owner.iq("set", ROOM, "configure", owner_form(fields)).await;
    assert_eq!(saved.attr("type"), Some("result"), "{saved:?}");
}

/// The room's name: that of its XEP-0045 §6.4 disco#info identity.
pub(crate) fn room_name(info: &Element) -> Option<&str> {
    info.children()
        .flat_map(Element::children)
        .find(|child| child.name() == "identity")?
        .attr("name")
}

#[tokio::test]
async fn an_owners_change_is_what_a_restarted_server_discovers() {
    let data = tempfile::tempdir().expect("data dir");
    let server = serve(data.path()).await;
    let mut owner = admin(&server).await;
    owner.join(ROOM, "admin").await;
    configure(&mut owner, LABORATORY).await;
    drop(owner);
    drop(server);

    let restarted = serve(data.path()).await;
    let mut owner = admin(&restarted).await;
    let info = owner.iq("get", ROOM, "info", disco_info()).await;

    assert_eq!(info.attr("type"), Some("result"), "{info:?}");
    assert_eq!(room_name(&info), Some("Laboratory"), "{info:?}");
    assert!(
        features(&info).contains(&"muc_passwordprotected".to_owned()),
        "{info:?}"
    );
}

#[tokio::test]
async fn a_destroyed_room_leaves_nothing_to_the_next_room_of_its_name() {
    let data = tempfile::tempdir().expect("data dir");
    let server = serve(data.path()).await;
    let mut owner = admin(&server).await;
    owner.join(ROOM, "admin").await;
    configure(&mut owner, LABORATORY).await;
    owner
        .send(
            Element::builder("message", "jabber:client")
                .attr(attr!("to"), ROOM)
                .append(
                    Element::builder("x", NS_MUC_USER)
                        .append(
                            Element::builder("invite", NS_MUC_USER)
                                .attr(attr!("to"), format!("bob@{TENANT}"))
                                .build(),
                        )
                        .build(),
                )
                .build(),
        )
        .await;
    let destroy = Element::builder("query", NS_MUC_OWNER)
        .append(Element::builder("destroy", NS_MUC_OWNER).build())
        .build();
    let destroyed = owner.iq("set", ROOM, "destroy", destroy).await;
    assert_eq!(destroyed.attr("type"), Some("result"), "{destroyed:?}");
    let db = account_db(&server.state, TENANT);
    for (table, column, value) in [
        ("channels", "id", "lab"),
        ("muc_pending_invites", "room_jid", ROOM),
    ] {
        assert_eq!(
            rows(db.global_actor(), table, column, value).await,
            0,
            "{table}"
        );
    }
    drop((owner, server, db));

    let restarted = serve(data.path()).await;
    let mut owner = admin(&restarted).await;
    let recreated = owner.join(ROOM, "admin").await;

    assert!(
        statuses(&recreated).contains(&"201".to_owned()),
        "the room is a new one, without the old password: {recreated:?}"
    );
    let info = owner.iq("get", ROOM, "info", disco_info()).await;
    assert_ne!(room_name(&info), Some("Laboratory"), "{info:?}");
    assert!(
        features(&info).contains(&"muc_unsecured".to_owned()),
        "{info:?}"
    );
}

#[tokio::test]
async fn a_restarted_server_lists_and_finds_the_tenants_rooms() {
    let data = tempfile::tempdir().expect("data dir");
    let server = serve(data.path()).await;
    let mut owner = admin(&server).await;
    owner.join(ROOM, "admin").await;
    configure(&mut owner, LABORATORY).await;
    drop((owner, server));

    let restarted = serve(data.path()).await;
    let mut owner = admin(&restarted).await;
    let items = owner.iq("get", MUC_SERVICE, "items", disco_items()).await;
    assert_eq!(item_jids(&items), [ROOM], "{items:?}");

    let search = Element::builder("search", NS_SEARCH)
        .append(
            DataForm::new(FormType::Submit)
                .add_field(Field::form_type("urn:xmpp:channel-search:0:search-params"))
                .add_field(Field::new("q", FieldType::TextSingle).with_value("Laboratory"))
                .to_element(),
        )
        .build();
    let found = owner.iq("get", MUC_SERVICE, "search", search).await;
    let addresses: Vec<_> = found
        .children()
        .flat_map(Element::children)
        .filter(|child| child.name() == "item")
        .filter_map(|item| item.attr("address"))
        .collect();
    assert_eq!(addresses, [ROOM], "{found:?}");
}

#[tokio::test]
async fn an_invitation_to_a_tenants_room_can_be_declined() {
    let data = tempfile::tempdir().expect("data dir");
    let server = serve(data.path()).await;
    let mut owner = admin(&server).await;
    let mut bob = server.client(TENANT_HOST, TENANT, "bob", "web").await;
    owner.join(ROOM, "admin").await;
    let to_room = |name: &str, to: &str| {
        Element::builder("message", "jabber:client")
            .attr(attr!("to"), ROOM)
            .append(
                Element::builder("x", NS_MUC_USER)
                    .append(
                        Element::builder(name, NS_MUC_USER)
                            .attr(attr!("to"), format!("{to}@{TENANT}"))
                            .build(),
                    )
                    .build(),
            )
            .build()
    };
    let relayed = |stanza: &Element, name: &str| {
        stanza.attr("from") == Some(ROOM)
            && stanza
                .get_child("x", NS_MUC_USER)
                .is_some_and(|x| x.has_child(name, NS_MUC_USER))
    };
    owner.send(to_room("invite", "bob")).await;
    bob.receives(ARRIVES, |stanza| relayed(stanza, "invite"))
        .await
        .expect("the invitation");

    bob.send(to_room("decline", "admin")).await;

    owner
        .receives(ARRIVES, |stanza| relayed(stanza, "decline"))
        .await
        .expect("the inviter is told of the decline");
}
