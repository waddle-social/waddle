//! XEP-0050 tenant owner call commands over the production WebSocket transport.

#[cfg(feature = "test-support")]
#[path = "admin_calls_ws/lifecycle.rs"]
mod lifecycle;

use minidom::rxml::xml_ncname;
use minidom::Element;
use waddle_ws_test_support::iq::round_trip;
use waddle_ws_test_support::{TestServer, WsXmppClient};
use waddle_xmpp::admin::{
    NS_ADMIN_AUDIT_EXPORT, NS_ADMIN_AUDIT_LIST, NS_ADMIN_CALLS_END, NS_ADMIN_CALLS_END_ALL,
    NS_ADMIN_CALLS_LIST,
};
use waddle_xmpp::disco::{DISCO_INFO_NS, DISCO_ITEMS_NS};
use waddle_xmpp::ns::{JABBER_CLIENT, STANZAS};
use waddle_xmpp::xep::xep0004::{ToElement, NS_DATA_FORMS};
use waddle_xmpp::xep::xep0050::{Command, NS_COMMANDS};
use xmpp_parsers::iq::Iq;

const MEMBER_PASSWORD: &str = "test-member-password";

async fn connect(server: &TestServer, user: &str, password: &str) -> WsXmppClient {
    WsXmppClient::connect_and_auth(&server.ws_url(), "localhost", user, password, "calls")
        .await
        .expect("bind client")
}

async fn discover(client: &mut WsXmppClient, domain: &str) -> Element {
    discover_node(client, domain, DISCO_ITEMS_NS, NS_COMMANDS).await
}

async fn discover_node(client: &mut WsXmppClient, domain: &str, ns: &str, node: &str) -> Element {
    let query = Element::builder("query", ns)
        .attr(xml_ncname!("node").to_owned(), node)
        .build();
    let iq = Iq::Get {
        from: None,
        to: Some(domain.parse().expect("domain JID")),
        id: "discover".into(),
        payload: query,
    };
    Element::from(round_trip(client, iq).await)
}

async fn execute(client: &mut WsXmppClient, domain: &str, node: &str) -> Element {
    run_command(client, domain, Command::new(node)).await
}

async fn run_command(client: &mut WsXmppClient, domain: &str, command: Command) -> Element {
    let iq = Iq::Set {
        from: None,
        to: Some(domain.parse().expect("domain JID")),
        id: "call-admin".into(),
        payload: command.to_element(),
    };
    Element::from(round_trip(client, iq).await)
}

#[tokio::test]
async fn list_is_owner_only_and_reports_quota_when_empty() {
    let server = TestServer::start_with_extra_accounts(&[("alice", MEMBER_PASSWORD)]);
    let mut owner = connect(&server, "admin", server.fixed_account_password()).await;
    let mut member = connect(&server, "alice", MEMBER_PASSWORD).await;

    for (client, offered) in [(&mut owner, true), (&mut member, false)] {
        let disco = discover(client, "localhost").await;
        let query = disco
            .get_child("query", DISCO_ITEMS_NS)
            .expect("command list");
        for node in [
            NS_ADMIN_CALLS_LIST,
            NS_ADMIN_AUDIT_LIST,
            NS_ADMIN_AUDIT_EXPORT,
        ] {
            assert_eq!(
                query.children().any(|item| item.attr("node") == Some(node)),
                offered,
                "{disco:?}"
            );
        }
    }

    for node in [
        NS_ADMIN_AUDIT_LIST,
        NS_ADMIN_AUDIT_EXPORT,
        NS_ADMIN_CALLS_LIST,
        NS_ADMIN_CALLS_END,
        NS_ADMIN_CALLS_END_ALL,
    ] {
        let denied = execute(&mut member, "localhost", node).await;
        assert!(denied
            .get_child("error", JABBER_CLIENT)
            .expect("IQ error")
            .get_child("forbidden", STANZAS)
            .is_some());
        let hidden = discover_node(&mut member, "localhost", DISCO_INFO_NS, node).await;
        assert!(hidden
            .get_child("error", JABBER_CLIENT)
            .expect("IQ error")
            .get_child("item-not-found", STANZAS)
            .is_some());
    }

    let reply = execute(&mut owner, "localhost", NS_ADMIN_CALLS_LIST).await;
    assert_eq!(reply.attr("type"), Some("result"), "{reply:?}");
    let command = reply
        .get_child("command", NS_COMMANDS)
        .expect("list result");
    assert_eq!(command.attr("status"), Some("completed"));
    let form = command.get_child("x", NS_DATA_FORMS).expect("result form");
    assert_eq!(form.attr("type"), Some("result"));
    assert!(form.get_child("reported", NS_DATA_FORMS).is_some());
    assert!(form.get_child("field", NS_DATA_FORMS).is_none());
    assert!(form.get_child("item", NS_DATA_FORMS).is_none());
    let notes: Vec<_> = command
        .children()
        .filter(|child| child.name() == "note")
        .collect();
    assert_eq!(notes.len(), 3);
    assert!(notes.iter().all(|note| note.attr("type") == Some("info")));
    for label in ["Rooms", "Recordings", "Captioned calls"] {
        assert!(notes
            .iter()
            .any(|note| note.text().starts_with(&format!("{label}: 0 / "))));
    }
}
