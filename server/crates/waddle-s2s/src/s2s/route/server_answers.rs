//! What the server domain answers a remote entity (RFC 6120 §10.5.1): the
//! XEP-0030 discovery of the bare domain, XEP-0199 ping, and the refusal of
//! everything else. The S2S router answers an inbound stream with these,
//! and the accounts of another tenant of this process get exactly the same
//! answers (`server::routes::websocket::co_hosted`), since to a tenant its
//! co-hosted neighbours are remote servers.

use jid::{BareJid, DomainPart, DomainRef, Jid};
use minidom::Element;
use waddle_xmpp::disco::{DISCO_INFO_NS, DISCO_ITEMS_NS};
use waddle_xmpp::Stanza;
use xmpp_parsers::disco::{DiscoInfoResult, DiscoItemsResult, Feature, Identity};
use xmpp_parsers::iq::Iq;
use xmpp_parsers::stanza_error::{DefinedCondition, ErrorType};

use super::replies;

/// Whether an IQ request's query names a node.
pub(super) fn has_node(stanza: &Stanza) -> bool {
    match stanza {
        Stanza::Iq(iq) => match iq.as_ref() {
            Iq::Get { payload, .. } | Iq::Set { payload, .. } => {
                payload.attr("node").is_some()
                    && (payload.is("query", DISCO_INFO_NS) || payload.is("query", DISCO_ITEMS_NS))
            }
            Iq::Result { .. } | Iq::Error { .. } => false,
        },
        Stanza::Message(_) | Stanza::Presence(_) => false,
    }
}

/// The result answering an IQ request with `payload`, from its recipient.
pub(super) fn server_result(stanza: &Stanza, payload: Option<Element>) -> Option<Stanza> {
    let Stanza::Iq(iq) = stanza else {
        return None;
    };
    Some(Stanza::Iq(Box::new(Iq::Result {
        from: iq.to().cloned(),
        to: iq.from().cloned(),
        id: iq.id().to_owned(),
        payload,
    })))
}

fn item_not_found(stanza: &Stanza, home: &DomainRef) -> Option<Stanza> {
    let error = replies::error(
        home,
        ErrorType::Cancel,
        DefinedCondition::ItemNotFound,
        "No such node.",
    );
    replies::error_reply(stanza, error)
}

/// XEP-0030 §3.1: the server domain's identity and the one feature a
/// remote entity can rely on here. Further features are advertised to
/// remote askers only once verification has shown them (gate G21).
pub fn disco_info(stanza: &Stanza, home: &DomainRef) -> Option<Stanza> {
    if has_node(stanza) {
        return item_not_found(stanza, home);
    }
    let result = DiscoInfoResult {
        node: None,
        identities: vec![Identity {
            category: "server".to_owned(),
            type_: "im".to_owned(),
            lang: None,
            name: None,
        }],
        features: vec![Feature::new(DISCO_INFO_NS)],
        extensions: Vec::new(),
    };
    server_result(stanza, Some(Element::from(result)))
}

/// XEP-0030 §4: the services of the domain `home` that remote askers reach,
/// `services` being their domains.
pub fn disco_items(stanza: &Stanza, home: &DomainRef, services: Vec<DomainPart>) -> Option<Stanza> {
    if has_node(stanza) {
        return item_not_found(stanza, home);
    }
    let items = services
        .into_iter()
        .map(|domain| xmpp_parsers::disco::Item {
            jid: Jid::from(BareJid::from_parts(None, &domain)),
            node: None,
            name: None,
        })
        .collect();
    let result = DiscoItemsResult {
        node: None,
        items,
        rsm: None,
    };
    server_result(stanza, Some(Element::from(result)))
}

/// XEP-0199: the empty result of a ping of the server domain.
pub fn ping(stanza: &Stanza) -> Option<Stanza> {
    server_result(stanza, None)
}

/// The answer to a request, message or presence a remote entity may not
/// send to a service or the server domain (RFC 6121 §8.5.1, ADR-0020 D10):
/// `service-unavailable` from the addressed entity, and nothing for
/// presence, which is ignored.
pub fn refusal(stanza: &Stanza, home: &DomainRef) -> Option<Stanza> {
    if matches!(stanza, Stanza::Presence(_)) {
        return None;
    }
    replies::error_reply(stanza, replies::service_unavailable(home))
}
