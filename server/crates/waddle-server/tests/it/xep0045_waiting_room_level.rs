//! The waiting-room level of a room (#3336): `{urn:waddle:roomconfig}waitingroom`
//! in the owner's configuration form and in the room's public information.
//!
//! - XEP-0045 §10.2: an owner reads and changes it, and occupants are told
//!   with status 104 (§10.2.1).
//! - XEP-0045 §10.1.3: a value the service does not accept is
//!   `<not-acceptable/>`, and nothing in the form is applied.
//! - XEP-0045 §10: the configuration is the owners', so a room's admins and
//!   moderators are refused.
//! - XEP-0068 §3.4: the field has a name of Waddle's own in Clark notation.
#![cfg(feature = "test-support")]

/// An attribute name for an element builder.
macro_rules! attr {
    ($name:literal) => {
        minidom::rxml::xml_ncname!($name).to_owned()
    };
}

use minidom::Element;
use waddle_server::db::DatabasePool;
use waddle_server::test_support::make_server_owner;
use waddle_xmpp::admin::NS_CALL_WAITING_ROOM;
use waddle_xmpp::muc::presence::NS_MUC;
use waddle_xmpp::muc::waiting_room::FIELD_WAITING_ROOM;
use waddle_xmpp::muc::{DATA_FORMS_NS, NS_MUC_ADMIN, NS_MUC_OWNER};
use waddle_xmpp::ns::JABBER_CLIENT;
use waddle_xmpp::xep::xep0050::NS_COMMANDS;
use waddle_xmpp::xep::xep0503::NS_WADDLE_ROOM_METADATA;
use waddle_xmpp_core::disco::info::DISCO_INFO_NS;

use crate::co_hosted_tenant_federation::{
    account_db, disco_info, error_condition, owner_form, statuses, tenant, Client, Server, ARRIVES,
};
use crate::tenant_owned_room_catalog::{admin, configure, room_name, serve, ROOM};
use crate::tenant_owned_support::{open_own_databases_in, rows, TENANT, TENANT_HOST};

fn fields(form: &Element) -> impl Iterator<Item = &Element> {
    form.children().filter(|child| {
        child.is("field", DATA_FORMS_NS) && child.attr("var") == Some(FIELD_WAITING_ROOM)
    })
}

/// The level field of a data form anywhere in `iq`'s query.
fn level_field(iq: &Element) -> Option<&Element> {
    iq.children()
        .flat_map(Element::children)
        .filter(|child| child.is("x", DATA_FORMS_NS))
        .flat_map(fields)
        .next()
}

fn value(field: &Element) -> Option<String> {
    field.get_child("value", DATA_FORMS_NS).map(Element::text)
}

async fn public_level(client: &mut Client) -> Option<String> {
    let info = client.iq("get", ROOM, "info", disco_info()).await;
    level_field(&info).and_then(value)
}

async fn owners_form(owner: &mut Client) -> Element {
    let query = Element::builder("query", NS_MUC_OWNER).build();
    owner.iq("get", ROOM, "form", query).await
}

#[tokio::test]
async fn disco_omits_the_level_until_the_room_has_a_catalog_row() {
    let data = tempfile::tempdir().expect("data dir");
    let server = serve(data.path()).await;
    let mut owner = admin(&server).await;
    owner
        .send(
            Element::builder("presence", JABBER_CLIENT)
                .attr(attr!("to"), format!("{ROOM}/admin"))
                .append(Element::builder("x", NS_MUC).build())
                .build(),
        )
        .await;
    owner
        .receives(ARRIVES, |stanza| {
            statuses(stanza).iter().any(|code| code == "201")
        })
        .await
        .expect("room created and awaiting its owner configuration");
    let db = account_db(&server.state, TENANT);
    assert_eq!(rows(db.global_actor(), "channels", "id", "lab").await, 0);

    let owner_form = owners_form(&mut owner).await;
    let field = level_field(&owner_form).expect("the owner is offered the starting level");
    assert_eq!(field.attr("type"), Some("list-single"));
    assert_eq!(value(field).as_deref(), Some("outsiders"));

    let info = owner.iq("get", ROOM, "info", disco_info()).await;
    let query = info
        .get_child("query", DISCO_INFO_NS)
        .expect("disco result");
    let metadata = query
        .children()
        .filter(|child| child.is("x", DATA_FORMS_NS))
        .find(|form| {
            form.children().any(|field| {
                field.attr("var") == Some("FORM_TYPE")
                    && value(field).as_deref() == Some(NS_WADDLE_ROOM_METADATA)
            })
        })
        .expect("room metadata form");
    assert_eq!(
        fields(metadata).next().and_then(value),
        None,
        "catalogless room"
    );
    assert!(
        fields(metadata).next().is_none(),
        "level field must be absent"
    );
    configure(&mut owner, &[]).await;
    assert_eq!(rows(db.global_actor(), "channels", "id", "lab").await, 1);
    assert_eq!(public_level(&mut owner).await.as_deref(), Some("outsiders"));
}

/// The recorded changes, oldest first: room, actor's account, from and to.
async fn recorded(db: &DatabasePool) -> Vec<[String; 4]> {
    let conn = db.global().guard().await.expect("tenant database");
    let mut rows = conn
        .query(
            "SELECT room_jid, json_extract(payload_json, '$.actor.participant.member.account'), \
             json_extract(payload_json, '$.from'), json_extract(payload_json, '$.to') \
             FROM audit_records WHERE kind = 'call' AND call_id IS NULL \
             AND event_type = 'room_waiting_level_changed' ORDER BY occurred_at_ms, rowid",
            (),
        )
        .await
        .expect("audit records");
    let mut records = Vec::new();
    while let Some(row) = rows.next().await.expect("row") {
        records.push([0, 1, 2, 3].map(|column| row.get::<String>(column).expect("text")));
    }
    records
}

#[tokio::test]
async fn a_room_holds_outsiders_until_its_owner_says_otherwise() {
    let data = tempfile::tempdir().expect("data dir");
    let server = serve(data.path()).await;
    let mut owner = admin(&server).await;
    owner.join(ROOM, "admin").await;

    let form = owners_form(&mut owner).await;
    let field = level_field(&form).expect("the owner is offered the level");
    assert_eq!(field.attr("type"), Some("list-single"));
    assert_eq!(value(field).as_deref(), Some("outsiders"));
    let options: Vec<_> = field
        .children()
        .filter(|child| child.name() == "option")
        .filter_map(value)
        .collect();
    assert_eq!(options, ["off", "outsiders", "everyone"]);

    configure(&mut owner, &[]).await;
    let mut bob = server.client(TENANT_HOST, TENANT, "bob", "web").await;
    assert_eq!(public_level(&mut bob).await.as_deref(), Some("outsiders"));
    assert!(recorded(&account_db(&server.state, TENANT))
        .await
        .is_empty());
}

#[tokio::test]
async fn an_owners_level_is_public_recorded_and_outlives_the_process() {
    let data = tempfile::tempdir().expect("data dir");
    let server = serve(data.path()).await;
    let mut owner = admin(&server).await;
    owner.join(ROOM, "admin").await;
    configure(&mut owner, &[]).await;

    owner
        .send(
            Element::builder("iq", JABBER_CLIENT)
                .attr(attr!("type"), "set")
                .attr(attr!("id"), "level")
                .attr(attr!("to"), ROOM)
                .append(owner_form(&[(FIELD_WAITING_ROOM, "everyone")]))
                .build(),
        )
        .await;
    owner
        .receives(ARRIVES, |stanza| {
            stanza.name() == "message" && statuses(stanza).contains(&"104".to_owned())
        })
        .await
        .expect("occupants are told that the configuration changed");
    // A form that names the level it has already changes nothing.
    configure(&mut owner, &[(FIELD_WAITING_ROOM, "everyone")]).await;
    let form = owners_form(&mut owner).await;
    assert_eq!(
        level_field(&form).and_then(value).as_deref(),
        Some("everyone")
    );
    assert_eq!(public_level(&mut owner).await.as_deref(), Some("everyone"));
    assert_eq!(
        recorded(&account_db(&server.state, TENANT)).await,
        [[ROOM, "admin@rawkode.chat", "outsiders", "everyone"].map(str::to_owned)]
    );
    drop((owner, server));

    let restarted = serve(data.path()).await;
    let mut owner = admin(&restarted).await;
    assert_eq!(public_level(&mut owner).await.as_deref(), Some("everyone"));
}

/// Another replica set the level after this one loaded the room. A save
/// here that does not name it must not put the older level back.
#[tokio::test]
async fn a_save_that_does_not_name_the_level_leaves_it_alone() {
    let data = tempfile::tempdir().expect("data dir");
    let server = serve(data.path()).await;
    let mut owner = admin(&server).await;
    owner.join(ROOM, "admin").await;
    configure(&mut owner, &[]).await;
    let db = account_db(&server.state, TENANT);
    db.global()
        .guard()
        .await
        .expect("tenant database")
        .execute(
            "UPDATE channels SET waiting_room_level = 'everyone' WHERE id = 'lab'",
            (),
        )
        .await
        .expect("another replica's change");

    configure(&mut owner, &[("muc#roomconfig_roomname", "Laboratory")]).await;

    assert_eq!(public_level(&mut owner).await.as_deref(), Some("everyone"));
    assert!(recorded(&db).await.is_empty());
}

#[tokio::test]
async fn a_level_the_service_does_not_know_refuses_the_whole_form() {
    let data = tempfile::tempdir().expect("data dir");
    let server = serve(data.path()).await;
    let mut owner = admin(&server).await;
    owner.join(ROOM, "admin").await;
    configure(&mut owner, &[("muc#roomconfig_roomname", "Laboratory")]).await;

    for levels in [
        &["nobody"][..],
        &[""],
        &["Everyone"],
        &["everyone", "everyone"],
    ] {
        let mut form = vec![("muc#roomconfig_roomname", "Renamed")];
        form.extend(levels.iter().map(|level| (FIELD_WAITING_ROOM, *level)));
        let refused = owner.iq("set", ROOM, "refused", owner_form(&form)).await;
        assert_eq!(
            error_condition(&refused).as_deref(),
            Some("not-acceptable"),
            "{levels:?}: {refused:?}"
        );
    }

    let info = owner.iq("get", ROOM, "info", disco_info()).await;
    assert_eq!(room_name(&info), Some("Laboratory"), "{info:?}");
    assert_eq!(
        level_field(&info).and_then(value).as_deref(),
        Some("outsiders")
    );
}

/// Give the account `jid` an affiliation with [`ROOM`] (XEP-0045 §10.3).
async fn affiliate(owner: &mut Client, jid: &str, affiliation: &str) {
    let item = Element::builder("item", NS_MUC_ADMIN)
        .attr(attr!("jid"), jid)
        .attr(attr!("affiliation"), affiliation)
        .build();
    grant(owner, item).await;
}

async fn grant(owner: &mut Client, item: Element) {
    let query = Element::builder("query", NS_MUC_ADMIN).append(item).build();
    let granted = owner.iq("set", ROOM, "grant", query).await;
    assert_eq!(granted.attr("type"), Some("result"), "{granted:?}");
}

#[tokio::test]
async fn only_an_owner_sets_the_level() {
    let data = tempfile::tempdir().expect("data dir");
    let server = serve(data.path()).await;
    let mut owner = admin(&server).await;
    owner.join(ROOM, "admin").await;
    configure(&mut owner, &[]).await;
    let mut stranger = server.client(TENANT_HOST, TENANT, "bob", "web").await;
    let mut moderator = server.client(TENANT_HOST, TENANT, "mia", "web").await;
    let mut room_admin = server.client(TENANT_HOST, TENANT, "ada", "web").await;
    moderator.join(ROOM, "mia").await;
    let role = Element::builder("item", NS_MUC_ADMIN)
        .attr(attr!("nick"), "mia")
        .attr(attr!("role"), "moderator")
        .build();
    grant(&mut owner, role).await;
    affiliate(&mut owner, &format!("ada@{TENANT}"), "admin").await;
    room_admin.join(ROOM, "ada").await;

    for client in [&mut stranger, &mut moderator, &mut room_admin] {
        let refused = client
            .iq(
                "set",
                ROOM,
                "level",
                owner_form(&[(FIELD_WAITING_ROOM, "off")]),
            )
            .await;
        assert_eq!(
            error_condition(&refused).as_deref(),
            Some("forbidden"),
            "{refused:?}"
        );
    }
    assert_eq!(public_level(&mut owner).await.as_deref(), Some("outsiders"));
}

/// A tenant may name an account of another tenant as its administrator, who
/// then owns its rooms. Their change is recorded as a visitor's, with the
/// tenant the account is of.
#[tokio::test]
async fn an_owner_from_a_co_hosted_tenant_is_recorded_with_their_tenant() {
    let data = tempfile::tempdir().expect("data dir");
    let mut host = tenant(TENANT, TENANT_HOST);
    host.admins.push("alice@example.com".to_owned());
    let server = Server::start(&[tenant("example.com", "example.com"), host]).await;
    open_own_databases_in(&server.state, &[TENANT], data.path()).await;
    let mut owner = admin(&server).await;
    owner.join(ROOM, "admin").await;
    configure(&mut owner, &[]).await;
    affiliate(&mut owner, "alice@example.com", "owner").await;
    let mut alice = server
        .client("example.com", "example.com", "alice", "desk")
        .await;
    alice.join(ROOM, "alice").await;

    configure(&mut alice, &[(FIELD_WAITING_ROOM, "everyone")]).await;

    let conn = account_db(&server.state, TENANT);
    let conn = conn.global().guard().await.expect("tenant database");
    let mut rows = conn
        .query(
            "SELECT json_extract(payload_json, '$.actor.participant.visitor.account'), \
             json_extract(payload_json, '$.actor.participant.visitor.tenant') \
             FROM audit_records WHERE event_type = 'room_waiting_level_changed'",
            (),
        )
        .await
        .expect("audit records");
    let row = rows.next().await.expect("row").expect("one record");
    assert_eq!(
        [0, 1].map(|column| row.get::<String>(column).expect("text")),
        ["alice@example.com", "example.com"]
    );
}

/// The level, the rest of the form and the record of the change are kept or
/// lost together.
#[tokio::test]
async fn a_change_that_cannot_be_recorded_is_not_made() {
    let data = tempfile::tempdir().expect("data dir");
    let server = serve(data.path()).await;
    let mut owner = admin(&server).await;
    owner.join(ROOM, "admin").await;
    configure(&mut owner, &[("muc#roomconfig_roomname", "Laboratory")]).await;
    account_db(&server.state, TENANT)
        .global()
        .guard()
        .await
        .expect("tenant database")
        .execute(
            "CREATE TRIGGER fail_level BEFORE INSERT ON audit_records \
             WHEN NEW.event_type = 'room_waiting_level_changed' \
             BEGIN SELECT RAISE(ABORT, 'test audit failure'); END",
            (),
        )
        .await
        .expect("inject audit failure");

    let form = owner_form(&[
        ("muc#roomconfig_roomname", "Renamed"),
        (FIELD_WAITING_ROOM, "everyone"),
    ]);
    let refused = owner.iq("set", ROOM, "level", form).await;

    assert_eq!(
        error_condition(&refused).as_deref(),
        Some("internal-server-error"),
        "{refused:?}"
    );
    let unchanged = (Some("Laboratory".to_owned()), Some("outsiders".to_owned()));
    let info = owner.iq("get", ROOM, "info", disco_info()).await;
    let shown = |info: &Element| {
        (
            room_name(info).map(str::to_owned),
            level_field(info).and_then(value),
        )
    };
    assert_eq!(shown(&info), unchanged, "the room in use");
    drop((owner, server));
    let restarted = serve(data.path()).await;
    let mut owner = admin(&restarted).await;
    let info = owner.iq("get", ROOM, "info", disco_info()).await;
    assert_eq!(shown(&info), unchanged, "the room's row");
}

/// Where the tenant has no database of its own, its owners could not read
/// the record of a change. The default tenant's is the deployment's.
#[tokio::test]
async fn the_level_is_offered_only_where_its_changes_can_be_read() {
    let server = Server::hosting().await;
    let mut owner = admin(&server).await;
    owner.join(ROOM, "admin").await;
    configure(&mut owner, &[("muc#roomconfig_roomname", "Laboratory")]).await;

    let form = owners_form(&mut owner).await;
    assert_eq!(form.attr("type"), Some("result"), "{form:?}");
    assert!(level_field(&form).is_none(), "{form:?}");
    let submitted = owner_form(&[
        ("muc#roomconfig_roomname", "Renamed"),
        (FIELD_WAITING_ROOM, "everyone"),
    ]);
    let refused = owner.iq("set", ROOM, "level", submitted).await;
    assert_eq!(
        error_condition(&refused).as_deref(),
        Some("not-acceptable"),
        "{refused:?}"
    );
    let info = owner.iq("get", ROOM, "info", disco_info()).await;
    assert_eq!(room_name(&info), Some("Laboratory"), "{info:?}");

    let room = "den@muc.example.com";
    make_server_owner(&server.state, "alice@example.com").await;
    let mut alice = server
        .client("example.com", "example.com", "alice", "desk")
        .await;
    alice.join(room, "alice").await;
    let query = Element::builder("query", NS_MUC_OWNER).build();
    let form = alice.iq("get", room, "form", query).await;
    assert!(level_field(&form).is_some(), "{form:?}");
    let form = owner_form(&[(FIELD_WAITING_ROOM, "everyone")]);
    let saved = alice.iq("set", room, "level", form).await;
    assert_eq!(saved.attr("type"), Some("result"), "{saved:?}");
    assert_eq!(
        recorded(&server.state.deps.app_state.db_pool).await,
        [[room, "alice@example.com", "outsiders", "everyone"].map(str::to_owned)]
    );
}

/// A tenant without calls of its own has no call to raise the level for.
#[tokio::test]
async fn a_tenant_without_calls_has_no_level_to_raise() {
    let data = tempfile::tempdir().expect("data dir");
    let server = serve(data.path()).await;
    let mut owner = admin(&server).await;
    owner.join(ROOM, "admin").await;
    configure(&mut owner, &[]).await;

    let command = Element::builder("command", NS_COMMANDS)
        .attr(attr!("node"), NS_CALL_WAITING_ROOM)
        .build();
    let refused = owner.iq("set", ROOM, "raise", command).await;

    assert_eq!(
        error_condition(&refused).as_deref(),
        Some("item-not-found"),
        "{refused:?}"
    );
}
