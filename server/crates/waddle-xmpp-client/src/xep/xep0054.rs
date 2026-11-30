//! XEP-0054: vcard-temp, read side.
//!
//! The client only ever asks for another account's legacy vCard to learn the
//! account's full name (`FN`) when the newer XEP-0292 vCard4 node has none:
//! a `get` IQ addressed to the account's bare JID containing an empty
//! `<vCard xmlns='vcard-temp'/>`, answered with the same element populated.
//!
//! ```xml
//! <iq type='get' to='rawkode@rawkode.chat' id='v1'>
//!   <vCard xmlns='vcard-temp'/>
//! </iq>
//! ```

use minidom::Element;

/// Namespace of XEP-0054 vcard-temp.
pub const NS_VCARD_TEMP: &str = "vcard-temp";

const NS_CLIENT: &str = "jabber:client";

/// Build the `get` IQ that requests `target_jid`'s vcard-temp.
#[must_use]
pub fn build_fetch_vcard_temp_iq(target_jid: &str, request_id: &str) -> Element {
    Element::builder("iq", NS_CLIENT)
        .attr(minidom::rxml::xml_ncname!("type").to_owned(), "get")
        .attr(minidom::rxml::xml_ncname!("to").to_owned(), target_jid)
        .attr(minidom::rxml::xml_ncname!("id").to_owned(), request_id)
        .append(Element::builder("vCard", NS_VCARD_TEMP).build())
        .build()
}

/// The trimmed `FN` of the `<vCard/>` in a successful vcard-temp result, or
/// `None` when the vCard or its `FN` is absent or blank.
#[must_use]
pub fn parse_vcard_temp_full_name(iq: &Element) -> Option<String> {
    let text = iq
        .get_child("vCard", NS_VCARD_TEMP)?
        .get_child("FN", NS_VCARD_TEMP)?
        .text();
    let name = text.trim();
    (!name.is_empty()).then(|| name.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn element(xml: &str) -> Element {
        xml.parse().expect("valid xml")
    }

    #[test]
    fn fetch_iq_addresses_the_bare_jid_with_an_empty_vcard() {
        let iq = build_fetch_vcard_temp_iq("rawkode@rawkode.chat", "v1");
        assert_eq!(iq.attr("type"), Some("get"));
        assert_eq!(iq.attr("to"), Some("rawkode@rawkode.chat"));
        assert_eq!(iq.attr("id"), Some("v1"));
        let vcard = iq.get_child("vCard", NS_VCARD_TEMP).expect("vCard child");
        assert_eq!(vcard.children().count(), 0);
    }

    #[test]
    fn parses_a_trimmed_full_name() {
        let iq = element(
            "<iq xmlns='jabber:client' type='result'>\
             <vCard xmlns='vcard-temp'><FN> David Flanagan </FN><NICKNAME>rawkode</NICKNAME></vCard>\
             </iq>",
        );
        assert_eq!(
            parse_vcard_temp_full_name(&iq).as_deref(),
            Some("David Flanagan")
        );
    }

    #[test]
    fn missing_blank_or_foreign_full_names_are_absent() {
        let empty =
            element("<iq xmlns='jabber:client' type='result'><vCard xmlns='vcard-temp'/></iq>");
        let blank = element(
            "<iq xmlns='jabber:client' type='result'>\
             <vCard xmlns='vcard-temp'><FN>  </FN></vCard></iq>",
        );
        let foreign = element(
            "<iq xmlns='jabber:client' type='result'>\
             <vCard xmlns='urn:example'><FN>Alice</FN></vCard></iq>",
        );
        assert_eq!(parse_vcard_temp_full_name(&empty), None);
        assert_eq!(parse_vcard_temp_full_name(&blank), None);
        assert_eq!(parse_vcard_temp_full_name(&foreign), None);
    }
}
