//! The waiting-room level of a room (#3336): `{urn:waddle:roomconfig}waitingroom`
//! in the owner's configuration form and in the room's public information.
//!
//! - XEP-0045 §10.2: an owner reads and changes it, and occupants are told
//!   with status 104 (§10.2.1).
//! - XEP-0045 §10.1.3: a value the service does not accept is
//!   `<not-acceptable/>`, and nothing in the form is applied.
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

use crate::co_hosted_tenant_federation::{
    account_db, disco_info, error_condition, owner_form, statuses, Client, ARRIVES,
};
use crate::tenant_owned_room_catalog::{admin, configure, room_name, serve, ROOM};
use crate::tenant_owned_support::{TENANT, TENANT_HOST};

const LEVEL: &str = "{urn:waddle:roomconfig}waitingroom";
const NS_MUC_OWNER: &str = "http://jabber.org/protocol/muc#owner";
const NS_DATA: &str = "jabber:x:data";

fn fields(form: &Element) -> impl Iterator<Item = &Element> {
    form.children()
        .filter(|child| child.is("field", NS_DATA) && child.attr("var") == Some(LEVEL))
}

/// The level field of a data form anywhere in `iq`'s query.
fn level_field(iq: &Element) -> Option<&Element> {
    iq.children()
        .flat_map(Element::children)
        .filter(|child| child.is("x", NS_DATA))
        .flat_map(fields)
        .next()
}

fn value(field: &Element) -> Option<String> {
    field.get_child("value", NS_DATA).map(Element::text)
}

async fn public_level(client: &mut Client) -> Option<String> {
    let info = client.iq("get", ROOM, "info", disco_info()).await;
    level_field(&info).and_then(value)
}

async fn owners_form(owner: &mut Client) -> Element {
    let query = Element::builder("query", NS_MUC_OWNER).build();
    owner.iq("get", ROOM, "form", query).await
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
            Element::builder("iq", "jabber:client")
                .attr(attr!("type"), "set")
                .attr(attr!("id"), "level")
                .attr(attr!("to"), ROOM)
                .append(owner_form(&[(LEVEL, "everyone")]))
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
    configure(&mut owner, &[(LEVEL, "everyone")]).await;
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
        form.extend(levels.iter().map(|level| (LEVEL, *level)));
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

#[tokio::test]
async fn only_an_owner_sets_the_level() {
    let data = tempfile::tempdir().expect("data dir");
    let server = serve(data.path()).await;
    let mut owner = admin(&server).await;
    owner.join(ROOM, "admin").await;
    configure(&mut owner, &[]).await;
    let mut bob = server.client(TENANT_HOST, TENANT, "bob", "web").await;

    let refused = bob
        .iq("set", ROOM, "level", owner_form(&[(LEVEL, "off")]))
        .await;

    assert_eq!(
        error_condition(&refused).as_deref(),
        Some("forbidden"),
        "{refused:?}"
    );
    assert_eq!(public_level(&mut owner).await.as_deref(), Some("outsiders"));
}

/// A tenant without calls of its own has no call to raise the level for.
#[tokio::test]
async fn a_tenant_without_calls_has_no_level_to_raise() {
    let data = tempfile::tempdir().expect("data dir");
    let server = serve(data.path()).await;
    let mut owner = admin(&server).await;
    owner.join(ROOM, "admin").await;
    configure(&mut owner, &[]).await;

    let command = Element::builder("command", "http://jabber.org/protocol/commands")
        .attr(attr!("node"), "urn:waddle:call:waiting-room:0")
        .build();
    let refused = owner.iq("set", ROOM, "raise", command).await;

    assert_eq!(
        error_condition(&refused).as_deref(),
        Some("item-not-found"),
        "{refused:?}"
    );
}
