//! XEP-0050 tenant owner call commands over the production WebSocket transport.

#[cfg(feature = "test-support")]
#[path = "admin_calls_ws/lifecycle.rs"]
mod lifecycle;

use minidom::rxml::xml_ncname;
use minidom::Element;
use waddle_ws_test_support::iq::round_trip;
use waddle_ws_test_support::{TestServer, WsXmppClient};
use xmpp_parsers::iq::Iq;

const COMMANDS: &str = "http://jabber.org/protocol/commands";
const DISCO_ITEMS: &str = "http://jabber.org/protocol/disco#items";
const DATA: &str = "jabber:x:data";
const LIST: &str = "urn:waddle:admin:calls:list:0";
const MEMBER_PASSWORD: &str = "test-member-password";

async fn connect(server: &TestServer, user: &str, password: &str) -> WsXmppClient {
    WsXmppClient::connect_and_auth(&server.ws_url(), "localhost", user, password, "calls")
        .await
        .expect("bind client")
}

async fn discover(client: &mut WsXmppClient, domain: &str) -> Element {
    let query = Element::builder("query", DISCO_ITEMS)
        .attr(xml_ncname!("node").to_owned(), COMMANDS)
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
    let command = Element::builder("command", COMMANDS)
        .attr(xml_ncname!("node").to_owned(), node)
        .build();
    let iq = Iq::Set {
        from: None,
        to: Some(domain.parse().expect("domain JID")),
        id: "execute".into(),
        payload: command,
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
        let query = disco.get_child("query", DISCO_ITEMS).expect("command list");
        assert_eq!(
            query.children().any(|item| item.attr("node") == Some(LIST)),
            offered,
            "{disco:?}"
        );
    }

    let denied = execute(&mut member, "localhost", LIST).await;
    assert!(denied
        .get_child("error", "jabber:client")
        .expect("IQ error")
        .get_child("forbidden", "urn:ietf:params:xml:ns:xmpp-stanzas")
        .is_some());

    let reply = execute(&mut owner, "localhost", LIST).await;
    assert_eq!(reply.attr("type"), Some("result"), "{reply:?}");
    let command = reply.get_child("command", COMMANDS).expect("list result");
    assert_eq!(command.attr("status"), Some("completed"));
    let form = command.get_child("x", DATA).expect("result form");
    assert_eq!(form.attr("type"), Some("result"));
    assert!(form.get_child("reported", DATA).is_some());
    assert!(form.get_child("field", DATA).is_none());
    assert!(form.get_child("item", DATA).is_none());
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
