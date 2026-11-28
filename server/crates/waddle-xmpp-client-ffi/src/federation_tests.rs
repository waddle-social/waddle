//! `urn:waddle:s2s:0` account-domain feature probe.

use minidom::rxml::xml_ncname;
use minidom::Element;
use waddle_xmpp_client::discovery::{
    parse_disco_info_result, CLIENT_NS, DISCO_INFO_NS, WADDLE_S2S_FEATURE_NS,
};
use waddle_xmpp_client::{ClientError, StanzaError, StanzaErrorType};

use crate::federation::reaches_remote_rooms;
use crate::test_support::offline_client;

const DOMAIN: &str = "waddle.test";

fn feature(var: &str) -> Element {
    Element::builder("feature", DISCO_INFO_NS)
        .attr(xml_ncname!("var").to_owned(), var)
        .build()
}

fn account_domain_info(features: &[&str]) -> Element {
    let query = features
        .iter()
        .fold(Element::builder("query", DISCO_INFO_NS), |query, var| {
            query.append(feature(var))
        });
    Element::builder("iq", CLIENT_NS)
        .attr(xml_ncname!("type").to_owned(), "result")
        .attr(xml_ncname!("id").to_owned(), "disco-1")
        .attr(xml_ncname!("from").to_owned(), DOMAIN)
        .append(query.build())
        .build()
}

fn parsed(
    features: &[&str],
) -> waddle_xmpp_client::ClientResult<waddle_xmpp_client::discovery::DiscoInfoResult> {
    Ok(parse_disco_info_result(&account_domain_info(features), DOMAIN).expect("disco#info parses"))
}

#[test]
fn an_account_domain_listing_the_feature_reaches_remote_rooms() {
    let info = parsed(&[
        "http://jabber.org/protocol/disco#info",
        WADDLE_S2S_FEATURE_NS,
    ]);
    assert!(reaches_remote_rooms(&info));
}

#[test]
fn an_account_domain_without_the_feature_does_not() {
    let info = parsed(&[
        "http://jabber.org/protocol/disco#info",
        "http://jabber.org/protocol/muc",
    ]);
    assert!(!reaches_remote_rooms(&info));
}

#[test]
fn a_failed_lookup_offers_nothing() {
    let refused = Err(ClientError::StanzaError(StanzaError {
        error_type: StanzaErrorType::Cancel,
        condition: "service-unavailable".to_owned(),
        text: None,
        application_condition: None,
    }));
    assert!(!reaches_remote_rooms(&refused));
    assert!(!reaches_remote_rooms(&Err(ClientError::Disconnected)));
}

#[tokio::test]
async fn supports_remote_rooms_is_false_when_not_connected() {
    assert!(!offline_client().supports_remote_rooms().await);
}
