//! `urn:waddle:s2s:0` account-domain feature probe.

use minidom::rxml::xml_ncname;
use minidom::Element;
use waddle_xmpp_client::discovery::{
    parse_disco_info_result, CLIENT_NS, DISCO_INFO_NS, WADDLE_S2S_FEATURE_NS,
};
use waddle_xmpp_client::{ClientError, StanzaError, StanzaErrorType};

use crate::federation::{reaches_remote_rooms, server_identity_name};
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

fn info_with_identities(identities: &[(&str, &str, Option<&str>)]) -> Element {
    let query = identities
        .iter()
        .fold(
            Element::builder("query", DISCO_INFO_NS),
            |query, (category, kind, name)| {
                let mut identity = Element::builder("identity", DISCO_INFO_NS)
                    .attr(xml_ncname!("category").to_owned(), *category)
                    .attr(xml_ncname!("type").to_owned(), *kind);
                if let Some(name) = name {
                    identity = identity.attr(xml_ncname!("name").to_owned(), *name);
                }
                query.append(identity.build())
            },
        )
        .append(feature("http://jabber.org/protocol/disco#info"));
    Element::builder("iq", CLIENT_NS)
        .attr(xml_ncname!("type").to_owned(), "result")
        .attr(xml_ncname!("id").to_owned(), "disco-2")
        .attr(xml_ncname!("from").to_owned(), DOMAIN)
        .append(query.build())
        .build()
}

fn named(
    identities: &[(&str, &str, Option<&str>)],
) -> waddle_xmpp_client::ClientResult<waddle_xmpp_client::discovery::DiscoInfoResult> {
    Ok(
        parse_disco_info_result(&info_with_identities(identities), DOMAIN)
            .expect("disco#info parses"),
    )
}

#[test]
fn the_server_im_identity_name_is_the_server_name() {
    let info = named(&[
        ("conference", "text", Some("Chat")),
        ("server", "im", Some("  Rawkode Chat ")),
    ]);
    assert_eq!(server_identity_name(&info).as_deref(), Some("Rawkode Chat"));
}

#[test]
fn a_server_without_a_usable_name_has_none() {
    assert_eq!(
        server_identity_name(&named(&[("server", "im", None)])),
        None
    );
    assert_eq!(
        server_identity_name(&named(&[("server", "im", Some("  "))])),
        None
    );
    assert_eq!(
        server_identity_name(&named(&[("conference", "text", Some("Chat"))])),
        None
    );
    assert_eq!(server_identity_name(&Err(ClientError::Disconnected)), None);
}

#[tokio::test]
async fn server_display_name_is_none_when_not_connected() {
    assert_eq!(
        offline_client()
            .server_display_name(DOMAIN.to_owned())
            .await,
        None
    );
}
