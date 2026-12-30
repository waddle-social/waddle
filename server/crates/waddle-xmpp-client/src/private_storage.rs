//! XEP-0223: private data (bookmarks hold room nicknames and passwords) may
//! be written to PEP only where the account's server advertises PEP and
//! `pubsub#publish-options`. Asked of the account itself (XEP-0163, account
//! owner service discovery), with no `to`: the server answers for the
//! sender's own account (RFC 6120 §8.1.1.1).

use minidom::Element;

use crate::discovery::ids::next_id;
use crate::discovery::{CLIENT_NS, DISCO_INFO_NS};
use crate::error::ClientResult;
use crate::pubsub::NS_PUBSUB_PUBLISH_OPTIONS;
use crate::push::CommandDriver;

/// Whether the account's server advertises PEP and publish-options. A failed
/// query is an error, not a "no".
///
/// # Errors
///
/// Propagates disconnection, timeout and stanza errors from the query.
pub(crate) async fn account_stores_private_data<D: CommandDriver>(
    driver: &D,
) -> ClientResult<bool> {
    Ok(advertises_private_storage(
        &driver.send_iq(account_disco_iq()).await?,
    ))
}

/// The disco#info query for the account itself (no `to`).
#[must_use]
pub fn account_disco_iq() -> Element {
    Element::builder("iq", CLIENT_NS)
        .attr(minidom::rxml::xml_ncname!("type").to_owned(), "get")
        .attr(
            minidom::rxml::xml_ncname!("id").to_owned(),
            format!("disco-info-{}", next_id()),
        )
        .append(Element::builder("query", DISCO_INFO_NS).build())
        .build()
}

/// Whether a disco#info result names the `pubsub/pep` identity and the
/// publish-options feature (XEP-0223 §5).
#[must_use]
pub fn advertises_private_storage(reply: &Element) -> bool {
    let Some(query) = reply.get_child("query", DISCO_INFO_NS) else {
        return false;
    };
    let has_pep = query.children().any(|child| {
        child.is("identity", DISCO_INFO_NS)
            && child.attr("category") == Some("pubsub")
            && child.attr("type") == Some("pep")
    });
    let has_options = query.children().any(|child| {
        child.is("feature", DISCO_INFO_NS) && child.attr("var") == Some(NS_PUBSUB_PUBLISH_OPTIONS)
    });
    has_pep && has_options
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reply(children: &str) -> Element {
        format!(
            "<iq xmlns='jabber:client' type='result'><query xmlns='http://jabber.org/protocol/disco#info'>{children}</query></iq>"
        )
        .parse()
        .expect("xml")
    }

    const PEP: &str = "<identity category='pubsub' type='pep'/>";
    const OPTIONS: &str = "<feature var='http://jabber.org/protocol/pubsub#publish-options'/>";

    #[test]
    fn needs_both_the_pep_identity_and_publish_options() {
        assert!(advertises_private_storage(&reply(&format!(
            "{PEP}{OPTIONS}"
        ))));
        assert!(!advertises_private_storage(&reply(PEP)));
        assert!(!advertises_private_storage(&reply(OPTIONS)));
        assert!(!advertises_private_storage(&reply("")));
    }
}
