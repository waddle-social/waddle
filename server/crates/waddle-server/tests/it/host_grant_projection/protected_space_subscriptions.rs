use std::time::Duration;

use jid::{BareJid, FullJid};
use minidom::rxml::xml_ncname;
use minidom::Element;
use waddle_ws_test_support::iq::{receive_iq, round_trip, send_stanza};
use waddle_ws_test_support::stanza::{is_error, is_result, pubsub_subscribe, result_payload, set};
use waddle_ws_test_support::WsXmppClient;
use waddle_xmpp::pubsub::NS_PUBSUB;
use waddle_xmpp::stream_management::SM_NS;
use xmpp_parsers::iq::Iq;
use xmpp_parsers::stanza_error::DefinedCondition;

use super::host_grant_revocation_support::{authenticate_unbound, Replica};
use super::{CAROL, OWNER, PEER};

const STATE_DETACHED: i64 = 2;
const NS_PUBSUB_ERRORS: &str = "http://jabber.org/protocol/pubsub#errors";

pub(super) async fn receive_sm(client: &mut WsXmppClient, names: &[&str]) -> Element {
    client
        .recv_matching_within(Duration::from_secs(10), |frame| {
            frame
                .parse::<Element>()
                .is_ok_and(|element| names.iter().any(|name| element.is(*name, SM_NS)))
        })
        .await
        .expect("stream-management response")
        .parse()
        .expect("stream-management XML")
}

fn subscription_id(reply: &Iq, service: &BareJid, node: &str, full_jid: &str) -> String {
    let Iq::Result {
        from: Some(from),
        to: Some(to),
        ..
    } = reply
    else {
        panic!("expected addressed subscription result: {reply:?}");
    };
    assert_eq!(from.as_str(), service.as_str());
    assert_eq!(to.as_str(), full_jid);
    let subscription = result_payload(reply)
        .and_then(|pubsub| pubsub.get_child("subscription", NS_PUBSUB))
        .expect("subscription result");
    assert_eq!(subscription.attr("node"), Some(node));
    assert_eq!(subscription.attr("jid"), Some(PEER));
    assert_eq!(subscription.attr("subscription"), Some("subscribed"));
    subscription
        .attr("subid")
        .filter(|id| !id.is_empty())
        .expect("subid")
        .to_owned()
}

fn assert_pubsub_error(reply: &Iq, condition: DefinedCondition, extension: &str) {
    let Iq::Error { error, .. } = reply else {
        panic!("expected subscription error {extension}: {reply:?}");
    };
    assert_eq!(error.defined_condition, condition, "{reply:?}");
    assert!(
        error
            .other
            .as_ref()
            .is_some_and(|element| element.is(extension, NS_PUBSUB_ERRORS)),
        "{reply:?}"
    );
}
