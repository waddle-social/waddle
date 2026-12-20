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
//! - XEP-0045 §7.2.6 and §7.8.2: a room an administrator made is joined as it
//!   was made, and a member kept from a group conversation's history cannot
//!   hand it to the next one invited.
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
use waddle_xmpp::admin::{NS_ADMIN_CHANNELS_CREATE, NS_GROUP_DM_CREATE};
use waddle_xmpp::muc::owner::{FIELD_PASSWORD_PROTECTED, FIELD_ROOM_SECRET};
use waddle_xmpp::muc::presence::NS_MUC_USER;
use waddle_xmpp::muc::NS_MUC_OWNER;
use waddle_xmpp::ns::JABBER_CLIENT;
use waddle_xmpp::xep::xep0004::{DataForm, Field, FieldType, FormType, ToElement};
use waddle_xmpp::xep::xep0050::NS_COMMANDS;
use waddle_xmpp::xep::xep0297::NS_FORWARD;
use waddle_xmpp::xep::xep0433::{NS_CHANNEL_SEARCH, NS_CHANNEL_SEARCH_PARAMS};
use waddle_xmpp::xep::xep_waddle_group_dm::NS_GROUP_DM;
use waddle_xmpp::xep::NS_MAM;

use crate::co_hosted_tenant_federation::{
    account_db, disco_info, disco_items, error_condition, features, item_jids, owner_form,
    statuses, Client, Server, ARRIVES,
};
use crate::tenant_cohosted_admins::register_admin_channels_and_spaces;
use crate::tenant_owned_support::{open_own_databases_in, rows, TENANT, TENANT_HOST};
use crate::tenant_scoped_room_listings::member;

pub(crate) const ROOM: &str = "lab@muc.rawkode.chat";
const MUC_SERVICE: &str = "muc.rawkode.chat";
/// What the owner of [`ROOM`] makes of it.
const LABORATORY: &[(&str, &str)] = &[
    ("muc#roomconfig_roomname", "Laboratory"),
    (FIELD_PASSWORD_PROTECTED, "1"),
    (FIELD_ROOM_SECRET, "cauldronburn"),
];

/// The three-tenant server with `TENANT` on its database in `data`. Every
/// call is a new process as far as the rooms go: no room is loaded, and the
/// deployment's own database is new and empty.
pub(crate) async fn serve(data: &Path) -> Server {
    let server = Server::hosting().await;
    open_own_databases_in(&server.state, &[TENANT], data).await;
    register_admin_channels_and_spaces(&server.state).await;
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

/// The rows of [`ROOM`], each a table, a column and its value.
const LEFT_BEHIND: [(&str, &str, &str); 2] = [
    ("channels", "id", "lab"),
    ("muc_pending_invites", "room_jid", ROOM),
];

/// A mediated invitation of `invitee` to `room` (XEP-0045 §7.8.2), asking for
/// the given access to a group conversation's history.
fn invitation(room: &str, id: &str, invitee: &str, history: Option<&str>) -> Element {
    let access = history.map(|mode| {
        Element::builder("history-access", NS_GROUP_DM)
            .attr(attr!("mode"), mode)
            .build()
    });
    Element::builder("message", JABBER_CLIENT)
        .attr(attr!("to"), room)
        .attr(attr!("id"), id)
        .append(
            Element::builder("x", NS_MUC_USER)
                .append(
                    Element::builder("invite", NS_MUC_USER)
                        .attr(attr!("to"), format!("{invitee}@{TENANT}"))
                        .append_all(access)
                        .build(),
                )
                .build(),
        )
        .build()
}

#[tokio::test]
async fn a_destroyed_room_leaves_nothing_to_the_next_room_of_its_name() {
    let data = tempfile::tempdir().expect("data dir");
    let server = serve(data.path()).await;
    let mut owner = admin(&server).await;
    let mut bob = server.client(TENANT_HOST, TENANT, "bob", "web").await;
    owner.join(ROOM, "admin").await;
    configure(&mut owner, LABORATORY).await;
    owner.send(invitation(ROOM, "bob", "bob", None)).await;
    bob.receives(ARRIVES, |stanza| stanza.attr("id") == Some("bob"))
        .await
        .expect("the invitation");
    let db = account_db(&server.state, TENANT);
    for (table, column, value) in LEFT_BEHIND {
        assert_eq!(
            rows(db.global_actor(), table, column, value).await,
            1,
            "{table}"
        );
    }
    let destroy = Element::builder("query", NS_MUC_OWNER)
        .append(Element::builder("destroy", NS_MUC_OWNER).build())
        .build();
    let destroyed = owner.iq("set", ROOM, "destroy", destroy).await;
    assert_eq!(destroyed.attr("type"), Some("result"), "{destroyed:?}");
    for (table, column, value) in LEFT_BEHIND {
        assert_eq!(
            rows(db.global_actor(), table, column, value).await,
            0,
            "{table}"
        );
    }
    drop((owner, bob, server, db));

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

    let search = Element::builder("search", NS_CHANNEL_SEARCH)
        .append(
            DataForm::new(FormType::Submit)
                .add_field(Field::form_type(NS_CHANNEL_SEARCH_PARAMS))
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
        Element::builder("message", JABBER_CLIENT)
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

/// Run the ad-hoc command `node` of the tenant's server with `fields`, and
/// return the value its result gives `wanted`.
async fn command(client: &mut Client, node: &str, fields: Vec<Field>, wanted: &str) -> String {
    let form = fields.into_iter().fold(
        DataForm::new(FormType::Submit).add_field(Field::form_type(node)),
        DataForm::add_field,
    );
    let command = Element::builder("command", NS_COMMANDS)
        .attr(attr!("node"), node)
        .attr(attr!("action"), "execute")
        .append(form.to_element())
        .build();
    let reply = client.iq("set", TENANT, "command", command).await;
    reply
        .children()
        .flat_map(Element::children)
        .flat_map(Element::children)
        .find(|field| field.attr("var") == Some(wanted))
        .and_then(|field| field.children().next())
        .map(Element::text)
        .unwrap_or_else(|| panic!("{node} answers {wanted}: {reply:?}"))
}

/// A room made with the administrators' command, and not by joining it, is
/// listed, and who may enter is what its channel says.
#[tokio::test]
async fn a_room_an_administrator_made_is_listed_and_joined_as_its_channel() {
    let data = tempfile::tempdir().expect("data dir");
    let server = serve(data.path()).await;
    let mut owner = admin(&server).await;
    let room = command(
        &mut owner,
        NS_ADMIN_CHANNELS_CREATE,
        vec![
            Field::new("name", FieldType::TextSingle).with_value("Council"),
            Field::new("members_only", FieldType::Boolean).with_value("true"),
        ],
        "channel_jid",
    )
    .await;
    drop((owner, server));

    let restarted = serve(data.path()).await;
    let mut owner = admin(&restarted).await;
    let items = owner.iq("get", MUC_SERVICE, "items", disco_items()).await;
    assert_eq!(item_jids(&items), [room.as_str()], "{items:?}");

    // The fixture's permission store does not outlive its server.
    let (channel, _) = room.split_once('@').expect("the channel's address");
    member(&restarted.state, TENANT, channel, &format!("bob@{TENANT}")).await;
    let mut bob = restarted.client(TENANT_HOST, TENANT, "bob", "web").await;
    let mut eve = restarted.client(TENANT_HOST, TENANT, "eve", "web").await;
    let refused = eve.join(&room, "eve").await;
    assert_eq!(
        error_condition(&refused).as_deref(),
        Some("registration-required"),
        "{refused:?}"
    );
    let joined = bob.join(&room, "bob").await;
    let item = joined
        .children()
        .flat_map(Element::children)
        .find(|child| child.name() == "item")
        .unwrap_or_else(|| panic!("bob's standing: {joined:?}"));
    assert_eq!(item.attr("affiliation"), Some("member"), "{joined:?}");
}

/// A group conversation of Amy and Bea, in which Amy has written.
async fn conversation(server: &Server) -> (String, Client) {
    let mut amy = server.client(TENANT_HOST, TENANT, "amy", "web").await;
    drop(server.client(TENANT_HOST, TENANT, "bea", "web").await);
    let room = command(
        &mut amy,
        NS_GROUP_DM_CREATE,
        vec![
            Field::new("name", FieldType::TextSingle).with_value("Amy, Bea"),
            Field::new("member_jids", FieldType::ListMulti)
                .with_value(format!("amy@{TENANT}"))
                .add_value(format!("bea@{TENANT}")),
        ],
        "room_jid",
    )
    .await;
    amy.join(&room, "amy").await;
    amy.send(
        Element::builder("message", JABBER_CLIENT)
            .attr(attr!("to"), room.as_str())
            .attr(attr!("type"), "groupchat")
            .attr(attr!("id"), "before")
            .append(
                Element::builder("body", JABBER_CLIENT)
                    .append("before the others came")
                    .build(),
            )
            .build(),
    )
    .await;
    amy.receives(ARRIVES, |stanza| stanza.attr("id") == Some("before"))
        .await
        .expect("the message is in the conversation");
    (room, amy)
}

/// The access to the history that the invitation `id` says it gives.
async fn invited(client: &mut Client, id: &str) -> Option<String> {
    let invitation = client
        .receives(ARRIVES, |stanza| stanza.attr("id") == Some(id))
        .await
        .expect("the invitation");
    invitation
        .get_child("x", NS_MUC_USER)?
        .get_child("invite", NS_MUC_USER)?
        .get_child("history-access", NS_GROUP_DM)?
        .attr("mode")
        .map(str::to_owned)
}

/// The bodies of `room`'s archive that `client` is shown (XEP-0313).
async fn history(client: &mut Client, room: &str) -> Vec<String> {
    let query = Element::builder("query", NS_MAM).build();
    client
        .send(
            Element::builder("iq", JABBER_CLIENT)
                .attr(attr!("type"), "set")
                .attr(attr!("id"), "history")
                .attr(attr!("to"), room)
                .append(query)
                .build(),
        )
        .await;
    let frames = client
        .0
        .recv_until(|frame| {
            frame
                .parse::<Element>()
                .is_ok_and(|stanza| stanza.name() == "iq" && stanza.attr("id") == Some("history"))
        })
        .await
        .expect("the archive's answer");
    let last = frames.last().expect("an answer");
    assert!(last.contains("<fin"), "{last}");
    frames
        .iter()
        .filter_map(|frame| frame.parse::<Element>().ok())
        .filter_map(|stanza| {
            let forwarded = stanza
                .get_child("result", NS_MAM)?
                .get_child("forwarded", NS_FORWARD)?;
            let message = forwarded.get_child("message", JABBER_CLIENT)?;
            Some(message.get_child("body", JABBER_CLIENT)?.text())
        })
        .collect()
}

#[tokio::test]
async fn a_member_kept_from_the_history_cannot_hand_it_on() {
    let data = tempfile::tempdir().expect("data dir");
    let server = serve(data.path()).await;
    let (room, mut amy) = conversation(&server).await;
    let mut bob = server.client(TENANT_HOST, TENANT, "bob", "web").await;
    let mut cat = server.client(TENANT_HOST, TENANT, "cat", "web").await;
    let mut dan = server.client(TENANT_HOST, TENANT, "dan", "web").await;

    amy.send(invitation(&room, "bob", "bob", Some("from-join")))
        .await;
    assert_eq!(invited(&mut bob, "bob").await.as_deref(), Some("from-join"));
    bob.send(invitation(&room, "cat", "cat", Some("full")))
        .await;
    assert_eq!(invited(&mut cat, "cat").await.as_deref(), Some("from-join"));
    assert!(history(&mut cat, &room).await.is_empty());

    // Amy has seen all of it, and may.
    amy.send(invitation(&room, "dan", "dan", Some("full")))
        .await;
    assert_eq!(invited(&mut dan, "dan").await.as_deref(), Some("full"));
    assert_eq!(history(&mut dan, &room).await, ["before the others came"]);
}

/// An invitation that fails leaves nothing that would decide what the
/// invitee reads, or may hand on, when invited again.
#[tokio::test]
async fn a_failed_invitation_leaves_no_limit_on_the_history() {
    let data = tempfile::tempdir().expect("data dir");
    let server = serve(data.path()).await;
    let (room, mut amy) = conversation(&server).await;
    drop(server.client(TENANT_HOST, TENANT, "bob", "web").await);
    server
        .state
        .deps
        .app_state
        .db_pool
        .global()
        .guard()
        .await
        .expect("deployment database")
        .execute(
            "CREATE TRIGGER refuse_members BEFORE INSERT ON permission_tuples \
             BEGIN SELECT RAISE(ABORT, 'permission writes refused'); END",
            (),
        )
        .await
        .expect("refuse permission writes");

    amy.send(invitation(&room, "bob", "bob", Some("from-join")))
        .await;
    let refused = amy
        .receives(ARRIVES, |stanza| {
            stanza.attr("id") == Some("bob") && stanza.attr("type") == Some("error")
        })
        .await
        .expect("the invitation fails");

    assert_eq!(
        error_condition(&refused).as_deref(),
        Some("internal-server-error"),
        "{refused:?}"
    );
    assert_eq!(
        rows(
            account_db(&server.state, TENANT).global_actor(),
            "group_dm_archive_boundaries",
            "room_jid",
            &room
        )
        .await,
        0
    );
}
