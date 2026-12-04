//! Dedicated XEP-0133 (Service Administration) suite: the "Delete User"
//! command (`http://jabber.org/protocol/admin#delete-user`) over native
//! WebSocket, which is how an account is retired (ADR-0020 D8). The server
//! retires the account itself, so nothing opens its Turso file from outside.

use std::panic::{catch_unwind, AssertUnwindSafe};
use std::time::Duration;

use minidom::Element;
use waddle_ws_test_support::{TestServer, WsXmppClient};
use waddle_xmpp::xep::xep0004::{DataForm, Field, FieldType, FormType};

use super::admin_push_commands_ws::xep0050_wire_support::{assert_error, send, COMMANDS, DATA};

const NODE: &str = "http://jabber.org/protocol/admin#delete-user";
const ADMIN_FORM_TYPE: &str = "http://jabber.org/protocol/admin";
const DOMAIN: &str = "localhost";

async fn connect(server: &TestServer, user: &str, password: &str) -> WsXmppClient {
    WsXmppClient::connect_and_auth(&server.ws_url(), DOMAIN, user, password, "delete-user")
        .await
        .expect("connect")
}

/// Step one of XEP-0133: `execute` with no form. Returns the session id.
async fn start(client: &mut WsXmppClient, id: &str) -> (String, Element) {
    let prompt = send(
        client,
        id,
        DOMAIN,
        NODE,
        &[("action", "execute")],
        None,
        false,
    )
    .await;
    let command = prompt.get_child("command", COMMANDS).expect("command");
    let session = command.attr("sessionid").expect("sessionid").to_owned();
    (session, prompt.clone())
}

fn submission(form_type: &str, jids: &[&str]) -> DataForm {
    let mut accounts = Field::new("accountjids", FieldType::JidMulti);
    for jid in jids {
        accounts = accounts.add_value(*jid);
    }
    DataForm::new(FormType::Submit)
        .add_field(Field::form_type(form_type))
        .add_field(accounts)
}

/// Step two, as the specification shows it: the session id and the filled
/// form, no `action`.
async fn submit(client: &mut WsXmppClient, id: &str, session: &str, form: DataForm) -> Element {
    send(
        client,
        id,
        DOMAIN,
        NODE,
        &[("sessionid", session)],
        Some(form),
        false,
    )
    .await
}

async fn delete(client: &mut WsXmppClient, id: &str, jids: &[&str]) -> Element {
    let (session, _) = start(client, &format!("{id}-start")).await;
    submit(client, id, &session, submission(ADMIN_FORM_TYPE, jids)).await
}

fn notes(iq: &Element) -> Vec<(String, String)> {
    iq.get_child("command", COMMANDS)
        .expect("command")
        .children()
        .filter(|child| child.name() == "note")
        .map(|note| (note.attr("type").unwrap_or("info").to_owned(), note.text()))
        .collect()
}

fn assert_completed(iq: &Element) {
    assert_eq!(iq.attr("type"), Some("result"), "{iq:?}");
    let command = iq.get_child("command", COMMANDS).expect("command");
    assert_eq!(command.attr("status"), Some("completed"), "{iq:?}");
    assert_eq!(command.attr("node"), Some(NODE));
    assert!(
        command.get_child("x", DATA).is_none(),
        "XEP-0133 completes without a form"
    );
}

#[tokio::test]
async fn xep0133_delete_user_serves_the_specified_form() {
    let server = TestServer::start_with_extra_accounts(&[("alice", "alice-delete-password")]);
    let mut admin = connect(&server, "admin", server.fixed_account_password()).await;

    // The command is discoverable through disco#items on the commands node.
    admin
        .send(&format!(
            r#"<iq xmlns="jabber:client" type="get" id="items" to="{DOMAIN}"><query xmlns="http://jabber.org/protocol/disco#items" node="{COMMANDS}"/></iq>"#
        ))
        .await
        .expect("send disco#items");
    let items = admin
        .recv_matching(|frame| frame.contains("id='items'") || frame.contains("id=\"items\""))
        .await
        .expect("disco#items response");
    assert!(items.contains(NODE), "{items}");

    let (session, prompt) = start(&mut admin, "delete-user-1").await;
    let command = prompt.get_child("command", COMMANDS).expect("command");
    assert_eq!(prompt.attr("type"), Some("result"));
    assert_eq!(command.attr("status"), Some("executing"));
    assert_eq!(command.attr("node"), Some(NODE));
    assert!(!session.is_empty());
    let form = command.get_child("x", DATA).expect("form");
    assert_eq!(form.attr("type"), Some("form"));
    let fields: Vec<&Element> = form.children().filter(|c| c.name() == "field").collect();
    let form_type = fields
        .iter()
        .find(|field| field.attr("var") == Some("FORM_TYPE"))
        .expect("FORM_TYPE");
    assert_eq!(form_type.attr("type"), Some("hidden"));
    assert_eq!(
        form_type.get_child("value", DATA).expect("value").text(),
        ADMIN_FORM_TYPE
    );
    let accounts = fields
        .iter()
        .find(|field| field.attr("var") == Some("accountjids"))
        .expect("accountjids");
    assert_eq!(accounts.attr("type"), Some("jid-multi"));
    assert!(accounts.get_child("required", DATA).is_some());
}

#[tokio::test]
async fn xep0133_delete_user_retires_the_account_and_ends_its_session() {
    let server = TestServer::start_with_extra_accounts(&[
        ("alice", "alice-delete-password"),
        ("bob", "bob-delete-password"),
    ]);
    let mut admin = connect(&server, "admin", server.fixed_account_password()).await;
    let mut alice = connect(&server, "alice", "alice-delete-password").await;

    let response = delete(&mut admin, "delete-user-2", &["alice@localhost"]).await;
    assert_completed(&response);
    let notes = notes(&response);
    assert!(
        notes.iter().any(|(kind, _)| kind == "info"),
        "the retirement is counted: {notes:?}"
    );
    assert!(
        !notes.iter().any(|(kind, _)| kind == "warn"),
        "the serving replica confirmed ending the session: {notes:?}"
    );

    // The account's open stream was ended, and it cannot log in again.
    let ended = alice
        .recv_matching_within(Duration::from_secs(10), |_| false)
        .await;
    let error = ended.expect_err("the stream ends");
    assert!(
        !error.starts_with("Timeout"),
        "the stream was not closed: {error}"
    );
    assert!(
        WsXmppClient::connect_and_auth(
            &server.ws_url(),
            DOMAIN,
            "alice",
            "alice-delete-password",
            "again"
        )
        .await
        .is_err(),
        "a deleted account must not authenticate"
    );

    // Another account is untouched.
    let _bob = connect(&server, "bob", "bob-delete-password").await;

    // Deleting a retired account again completes and changes nothing more.
    let again = delete(&mut admin, "delete-user-3", &["alice@localhost"]).await;
    assert_completed(&again);
}

#[tokio::test]
async fn xep0133_delete_user_refuses_a_requester_who_is_not_an_owner() {
    let server = TestServer::start_with_extra_accounts(&[
        ("alice", "alice-delete-password"),
        ("bob", "bob-delete-password"),
    ]);
    let mut bob = connect(&server, "bob", "bob-delete-password").await;

    let prompt = send(
        &mut bob,
        "bob-start",
        DOMAIN,
        NODE,
        &[("action", "execute")],
        None,
        false,
    )
    .await;
    assert_error(&prompt, "forbidden");
    let submitted = send(
        &mut bob,
        "bob-submit",
        DOMAIN,
        NODE,
        &[],
        Some(submission(ADMIN_FORM_TYPE, &["alice@localhost"])),
        false,
    )
    .await;
    assert_error(&submitted, "forbidden");

    // Alice kept her account.
    let _alice = connect(&server, "alice", "alice-delete-password").await;
}

#[tokio::test]
async fn xep0133_delete_user_rejects_malformed_submissions() {
    let server = TestServer::start_with_extra_accounts(&[("alice", "alice-delete-password")]);
    let mut admin = connect(&server, "admin", server.fixed_account_password()).await;

    let too_many: Vec<String> = (0..11).map(|n| format!("user{n}@localhost")).collect();
    let too_many: Vec<&str> = too_many.iter().map(String::as_str).collect();
    let cases: Vec<(&str, DataForm)> = vec![
        (
            "foreign-form-type",
            submission("urn:waddle:admin:users:list:0", &["alice@localhost"]),
        ),
        ("no-accounts", submission(ADMIN_FORM_TYPE, &[])),
        (
            "no-field",
            DataForm::new(FormType::Submit).add_field(Field::form_type(ADMIN_FORM_TYPE)),
        ),
        ("domain-only", submission(ADMIN_FORM_TYPE, &["localhost"])),
        (
            "resource",
            submission(ADMIN_FORM_TYPE, &["alice@localhost/phone"]),
        ),
        (
            "remote-domain",
            submission(ADMIN_FORM_TYPE, &["alice@remote.example"]),
        ),
        ("too-many", submission(ADMIN_FORM_TYPE, &too_many)),
    ];
    for (id, form) in cases {
        let (session, _) = start(&mut admin, &format!("{id}-start")).await;
        let response = submit(&mut admin, id, &session, form).await;
        assert_error(&response, "bad-request");
    }

    // XEP-0050 `next` and `prev` have no meaning for the single-stage form.
    let (session, _) = start(&mut admin, "next-start").await;
    let response = send(
        &mut admin,
        "next",
        DOMAIN,
        NODE,
        &[("sessionid", session.as_str()), ("action", "next")],
        Some(submission(ADMIN_FORM_TYPE, &["alice@localhost"])),
        false,
    )
    .await;
    assert_error(&response, "bad-request");

    // Nothing above retired alice.
    let _alice = connect(&server, "alice", "alice-delete-password").await;
}

/// The retirement is written to the tenant's own Turso file by the running
/// server and survives it: after a restart on the same data directory the
/// server refuses to provision the JID again.
#[tokio::test]
async fn xep0133_delete_user_retirement_survives_restart_and_refuses_the_jid() {
    let directory = tempfile::tempdir().expect("temp dir");
    let database_url = format!(
        "sqlite://{}?mode=rwc",
        directory.path().join("retire.sqlite3").display()
    );
    let accounts = [("alice", "alice-delete-password")];

    let first = TestServer::start_persistent_with_extra_accounts(&database_url, &accounts);
    let mut admin = connect(&first, "admin", first.fixed_account_password()).await;
    let response = delete(&mut admin, "delete-user-4", &["alice@localhost"]).await;
    assert_completed(&response);
    drop(admin);
    drop(first);

    // The same deployment seeds alice again at startup. The ledger holds her
    // JID, so provisioning it fails and the server does not start.
    let restarted = catch_unwind(AssertUnwindSafe(|| {
        TestServer::start_persistent_with_extra_accounts(&database_url, &accounts)
    }));
    let panic = restarted
        .err()
        .expect("a retired JID must not be provisioned");
    let message = panic
        .downcast_ref::<String>()
        .cloned()
        .or_else(|| panic.downcast_ref::<&str>().map(|s| (*s).to_owned()))
        .unwrap_or_default();
    assert!(
        message.contains("retired"),
        "the server must refuse the JID because it is retired: {message}"
    );

    // Without the retired account the same data directory starts, and the
    // JID still cannot log in.
    let third = TestServer::start_persistent_with_extra_accounts(&database_url, &[]);
    assert!(WsXmppClient::connect_and_auth(
        &third.ws_url(),
        DOMAIN,
        "alice",
        "alice-delete-password",
        "after-restart"
    )
    .await
    .is_err());
}
