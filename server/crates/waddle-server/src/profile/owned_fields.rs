//! Identity-provider-owned profile fields on client vCard writes.
//!
//! A user's display name and picture come from their identity
//! provider; only the OIDC publish chain writes them. A client may
//! still write the other vCard fields it owns (nickname, pronouns,
//! note, URL, ...), and because XEP-0054 `vcard-temp` sets and
//! XEP-0292 vCard4 publishes replace the whole card, every client
//! write is reconciled against the stored card:
//!
//! - A write that omits the name (`FN` / `fn`) or picture
//!   (`PHOTO` / `photo`) keeps the stored values: the server copies
//!   them into the card it stores.
//! - A write that carries them with the stored values is accepted
//!   unchanged, so a read-modify-write of the whole card succeeds.
//! - A write that carries a different value, or an empty element where
//!   a value is stored, is refused with
//!   [`ProviderOwnedField`] so the caller can answer `<not-allowed/>`.

use waddle_xmpp::xep::xep0054::NS_VCARD as NS_VCARD_TEMP;
use waddle_xmpp::xep::xep0292::NS_VCARD4;
use xmpp_parsers::minidom::Element;

/// A profile field the identity provider owns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderOwnedField {
    /// The display name (vcard-temp `FN`, vCard4 `fn`).
    Name,
    /// The profile picture (XEP-0084 avatar nodes, vcard-temp
    /// `PHOTO`, vCard4 `photo`).
    Picture,
}

impl ProviderOwnedField {
    /// Human-readable `<text/>` for the `<not-allowed/>` refusal.
    pub fn refusal_text(self) -> &'static str {
        match self {
            Self::Name => {
                "Your display name comes from your sign-in provider and cannot be changed here."
            }
            Self::Picture => {
                "Your profile picture comes from your sign-in provider and cannot be changed here."
            }
        }
    }
}

/// The comparable value of one owned property instance.
#[derive(Debug, PartialEq, Eq)]
enum OwnedValue {
    Text(String),
    VcardTempPhoto {
        mime: String,
        binval: String,
        extval: String,
    },
}

/// One vCard surface's element names for the owned properties.
struct Surface {
    ns: &'static str,
    name: &'static str,
    picture: &'static str,
    value: fn(ProviderOwnedField, &Element) -> Option<OwnedValue>,
}

const VCARD_TEMP: Surface = Surface {
    ns: NS_VCARD_TEMP,
    name: "FN",
    picture: "PHOTO",
    value: vcard_temp_value,
};

const VCARD4: Surface = Surface {
    ns: NS_VCARD4,
    name: "fn",
    picture: "photo",
    value: vcard4_value,
};

impl Surface {
    fn element_name(&self, field: ProviderOwnedField) -> &'static str {
        match field {
            ProviderOwnedField::Name => self.name,
            ProviderOwnedField::Picture => self.picture,
        }
    }

    fn properties<'a>(
        &self,
        card: &'a Element,
        field: ProviderOwnedField,
    ) -> impl Iterator<Item = &'a Element> {
        let name = self.element_name(field);
        let ns = self.ns;
        card.children()
            .filter(move |child| child.name() == name && child.ns() == ns)
    }

    fn values(&self, card: &Element, field: ProviderOwnedField) -> Vec<OwnedValue> {
        self.properties(card, field)
            .filter_map(|property| (self.value)(field, property))
            .collect()
    }

    fn reconcile(
        &self,
        stored: Option<&Element>,
        submitted: &Element,
    ) -> Result<Element, ProviderOwnedField> {
        let mut card = submitted.clone();
        for field in [ProviderOwnedField::Name, ProviderOwnedField::Picture] {
            if self.properties(submitted, field).next().is_some() {
                let stored_values = stored
                    .map(|stored| self.values(stored, field))
                    .unwrap_or_default();
                if self.values(submitted, field) != stored_values {
                    return Err(field);
                }
            }
            let name = self.element_name(field);
            while card.remove_child(name, self.ns).is_some() {}
            if let Some(stored) = stored {
                for property in self.properties(stored, field) {
                    card.append_child(property.clone());
                }
            }
        }
        Ok(card)
    }
}

fn trimmed(text: String) -> Option<String> {
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_string())
}

fn child_text(property: &Element, name: &str, ns: &str) -> String {
    property
        .get_child(name, ns)
        .map(Element::text)
        .unwrap_or_default()
}

fn vcard_temp_value(field: ProviderOwnedField, property: &Element) -> Option<OwnedValue> {
    match field {
        ProviderOwnedField::Name => trimmed(property.text()).map(OwnedValue::Text),
        ProviderOwnedField::Picture => {
            let mime = child_text(property, "TYPE", NS_VCARD_TEMP)
                .trim()
                .to_ascii_lowercase();
            // BINVAL is often line-wrapped; whitespace is not data.
            let binval: String = child_text(property, "BINVAL", NS_VCARD_TEMP)
                .chars()
                .filter(|c| !c.is_whitespace())
                .collect();
            let extval = child_text(property, "EXTVAL", NS_VCARD_TEMP)
                .trim()
                .to_string();
            if binval.is_empty() && extval.is_empty() {
                return None;
            }
            Some(OwnedValue::VcardTempPhoto {
                mime,
                binval,
                extval,
            })
        }
    }
}

fn vcard4_value(field: ProviderOwnedField, property: &Element) -> Option<OwnedValue> {
    let value_name = match field {
        ProviderOwnedField::Name => "text",
        ProviderOwnedField::Picture => "uri",
    };
    trimmed(child_text(property, value_name, NS_VCARD4)).map(OwnedValue::Text)
}

/// Reconcile a client's XEP-0054 `vcard-temp` set against the stored
/// card. Returns the card to store, or the owned field the write
/// would change.
pub fn reconcile_client_vcard_temp(
    stored: Option<&Element>,
    submitted: &Element,
) -> Result<Element, ProviderOwnedField> {
    VCARD_TEMP.reconcile(stored, submitted)
}

/// Reconcile a client's XEP-0292 vCard4 publish against the stored
/// item. Returns the payload to store, or the owned field the publish
/// would change.
pub fn reconcile_client_vcard4(
    stored: Option<&Element>,
    submitted: &Element,
) -> Result<Element, ProviderOwnedField> {
    VCARD4.reconcile(stored, submitted)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(xml: &str) -> Element {
        xml.parse().expect("valid xml")
    }

    const STORED_V4: &str = "<vcard xmlns='urn:ietf:params:xml:ns:vcard-4.0'>\
        <fn><text>Alice Provider</text></fn>\
        <photo><parameters><mediatype><text>image/png</text></mediatype></parameters>\
        <uri>xmpp:alice@example.com?pubsub;action=retrieve;node=urn:xmpp:avatar:data;item=abc</uri></photo>\
        <note><text>old note</text></note>\
        </vcard>";

    #[test]
    fn vcard4_without_owned_fields_keeps_the_stored_name_and_picture() {
        let stored = parse(STORED_V4);
        let submitted = parse(
            "<vcard xmlns='urn:ietf:params:xml:ns:vcard-4.0'>\
             <nickname><text>Al</text></nickname></vcard>",
        );
        let card = reconcile_client_vcard4(Some(&stored), &submitted).expect("accepted");
        let parsed = waddle_xmpp::xep::xep0292::parse_vcard4(&card);
        assert_eq!(parsed.full_name.as_deref(), Some("Alice Provider"));
        assert_eq!(
            parsed.photo_uri.as_deref(),
            Some(
                "xmpp:alice@example.com?pubsub;action=retrieve;node=urn:xmpp:avatar:data;item=abc"
            )
        );
        assert_eq!(parsed.nickname.as_deref(), Some("Al"));
        assert_eq!(parsed.note, None, "the client's card replaces other fields");
    }

    #[test]
    fn vcard4_carrying_the_stored_values_is_accepted() {
        let stored = parse(STORED_V4);
        let submitted = parse(
            "<vcard xmlns='urn:ietf:params:xml:ns:vcard-4.0'>\
             <fn><text> Alice Provider </text></fn>\
             <photo><uri>xmpp:alice@example.com?pubsub;action=retrieve;node=urn:xmpp:avatar:data;item=abc</uri></photo>\
             <note><text>new note</text></note></vcard>",
        );
        let card = reconcile_client_vcard4(Some(&stored), &submitted).expect("accepted");
        assert_eq!(card.children().filter(|c| c.name() == "fn").count(), 1);
        assert_eq!(card.children().filter(|c| c.name() == "photo").count(), 1);
    }

    #[test]
    fn vcard4_with_a_different_name_is_refused() {
        let stored = parse(STORED_V4);
        let submitted = parse(
            "<vcard xmlns='urn:ietf:params:xml:ns:vcard-4.0'>\
             <fn><text>Mallory</text></fn></vcard>",
        );
        assert_eq!(
            reconcile_client_vcard4(Some(&stored), &submitted),
            Err(ProviderOwnedField::Name)
        );
    }

    #[test]
    fn vcard4_with_a_name_where_none_is_stored_is_refused() {
        let submitted = parse(
            "<vcard xmlns='urn:ietf:params:xml:ns:vcard-4.0'>\
             <fn><text>Mallory</text></fn></vcard>",
        );
        assert_eq!(
            reconcile_client_vcard4(None, &submitted),
            Err(ProviderOwnedField::Name)
        );
    }

    #[test]
    fn vcard4_with_a_different_photo_is_refused() {
        let stored = parse(STORED_V4);
        let submitted = parse(
            "<vcard xmlns='urn:ietf:params:xml:ns:vcard-4.0'>\
             <photo><uri>https://evil.example/me.png</uri></photo></vcard>",
        );
        assert_eq!(
            reconcile_client_vcard4(Some(&stored), &submitted),
            Err(ProviderOwnedField::Picture)
        );
    }

    #[test]
    fn vcard4_with_an_empty_name_over_a_stored_one_is_refused() {
        let stored = parse(STORED_V4);
        let submitted =
            parse("<vcard xmlns='urn:ietf:params:xml:ns:vcard-4.0'><fn><text/></fn></vcard>");
        assert_eq!(
            reconcile_client_vcard4(Some(&stored), &submitted),
            Err(ProviderOwnedField::Name)
        );
    }

    const STORED_TEMP: &str = "<vCard xmlns='vcard-temp'>\
        <FN>Alice Provider</FN>\
        <PHOTO><TYPE>image/png</TYPE><BINVAL>QUJD\nREVG</BINVAL></PHOTO>\
        <NICKNAME>al</NICKNAME>\
        </vCard>";

    #[test]
    fn vcard_temp_without_owned_fields_keeps_the_stored_name_and_photo() {
        let stored = parse(STORED_TEMP);
        let submitted = parse("<vCard xmlns='vcard-temp'><DESC>hello</DESC></vCard>");
        let card = reconcile_client_vcard_temp(Some(&stored), &submitted).expect("accepted");
        let parsed = waddle_xmpp::xep::xep0054::parse_vcard_element(&card).expect("vcard");
        assert_eq!(parsed.full_name.as_deref(), Some("Alice Provider"));
        assert!(parsed.photo.is_some());
        assert_eq!(parsed.desc.as_deref(), Some("hello"));
        assert_eq!(parsed.nickname, None);
    }

    #[test]
    fn vcard_temp_round_trip_with_rewrapped_binval_is_accepted() {
        let stored = parse(STORED_TEMP);
        let submitted = parse(
            "<vCard xmlns='vcard-temp'><FN>Alice Provider</FN>\
             <PHOTO><TYPE>IMAGE/PNG</TYPE><BINVAL>QUJDREVG</BINVAL></PHOTO>\
             <NICKNAME>ally</NICKNAME></vCard>",
        );
        assert!(reconcile_client_vcard_temp(Some(&stored), &submitted).is_ok());
    }

    #[test]
    fn vcard_temp_with_a_different_name_is_refused() {
        let stored = parse(STORED_TEMP);
        let submitted = parse("<vCard xmlns='vcard-temp'><FN>Mallory</FN></vCard>");
        assert_eq!(
            reconcile_client_vcard_temp(Some(&stored), &submitted),
            Err(ProviderOwnedField::Name)
        );
    }

    #[test]
    fn vcard_temp_with_a_different_photo_is_refused() {
        let stored = parse(STORED_TEMP);
        let submitted = parse(
            "<vCard xmlns='vcard-temp'>\
             <PHOTO><TYPE>image/png</TYPE><BINVAL>WFla</BINVAL></PHOTO></vCard>",
        );
        assert_eq!(
            reconcile_client_vcard_temp(Some(&stored), &submitted),
            Err(ProviderOwnedField::Picture)
        );
    }

    #[test]
    fn vcard_temp_with_a_photo_and_no_stored_card_is_refused() {
        let submitted = parse(
            "<vCard xmlns='vcard-temp'>\
             <PHOTO><EXTVAL>https://example.com/me.png</EXTVAL></PHOTO></vCard>",
        );
        assert_eq!(
            reconcile_client_vcard_temp(None, &submitted),
            Err(ProviderOwnedField::Picture)
        );
    }
}
