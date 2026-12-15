//! XEP-0264 thumbnail metadata shared by the client and server.

use crate::link_preview::PreviewImageMediaType;
use minidom::Element;
use serde::{Deserialize, Serialize};
use std::fmt;
use url::Url;

/// Namespace for XEP-0264 thumbnail elements.
pub const NS_THUMBNAILS: &str = "urn:xmpp:thumbs:1";

/// An HTTPS thumbnail or an encrypted thumbnail using the XEP-0454 URI syntax.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "String")]
pub struct ThumbnailUri(String);

// A signed query or an AES-GCM fragment contains secrets.
impl fmt::Debug for ThumbnailUri {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ThumbnailUri([redacted])")
    }
}

impl ThumbnailUri {
    /// Borrow the URI as supplied in the metadata.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for ThumbnailUri {
    type Error = InvalidThumbnailUri;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        if value.contains(|c: char| c.is_control() || c.is_whitespace() || c == '\\') {
            return Err(InvalidThumbnailUri);
        }
        let target = if let Some(rest) = value.strip_prefix("aesgcm://") {
            let (target, secret) = rest.split_once('#').ok_or(InvalidThumbnailUri)?;
            // 12-byte IV followed by the 32-byte key. Reject extra fragments.
            if secret.len() != 88 || !secret.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(InvalidThumbnailUri);
            }
            target
        } else {
            value
                .get(..8)
                .filter(|s| s.eq_ignore_ascii_case("https://"))
                .ok_or(InvalidThumbnailUri)?;
            &value[8..]
        };
        // URL parsers can repair an empty authority or remove empty userinfo.
        let authority = target
            .split(['/', '?', '#'])
            .next()
            .ok_or(InvalidThumbnailUri)?;
        let valid = !authority.is_empty()
            && !authority.contains('@')
            && Url::parse(&format!("https://{target}")).is_ok_and(|url| url.has_host());
        valid.then_some(Self(value)).ok_or(InvalidThumbnailUri)
    }
}

/// The URI is malformed or uses an unsupported retrieval scheme.
#[derive(Debug, thiserror::Error)]
#[error("invalid or unsupported thumbnail URI")]
pub struct InvalidThumbnailUri;

/// Dimensions are display hints only. Never allocate a bitmap from these values.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Thumbnail {
    /// Location or content identifier for the thumbnail.
    pub uri: ThumbnailUri,
    /// Supported raster image type, when supplied.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub media_type: Option<PreviewImageMediaType>,
    /// Intended display width in pixels.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub width: Option<u16>,
    /// Intended display height in pixels.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub height: Option<u16>,
}

impl Thumbnail {
    /// Ignore invalid optional thumbnails without discarding the original file.
    #[must_use]
    pub fn parse(element: &Element) -> Option<Self> {
        if !element.is("thumbnail", NS_THUMBNAILS) {
            return None;
        }
        Some(Self {
            uri: ThumbnailUri::try_from(element.attr("uri")?.to_owned()).ok()?,
            media_type: element
                .attr("media-type")
                .map(str::parse)
                .transpose()
                .ok()?,
            width: element.attr("width").map(str::parse).transpose().ok()?,
            height: element.attr("height").map(str::parse).transpose().ok()?,
        })
    }

    /// Build a child of the XEP-0446 file metadata element.
    #[must_use]
    pub fn to_element(&self) -> Element {
        Element::builder("thumbnail", NS_THUMBNAILS)
            .attr(
                minidom::rxml::xml_ncname!("uri").to_owned(),
                self.uri.as_str(),
            )
            .attr(
                minidom::rxml::xml_ncname!("media-type").to_owned(),
                self.media_type.map(PreviewImageMediaType::as_str),
            )
            .attr(
                minidom::rxml::xml_ncname!("width").to_owned(),
                self.width.map(|n| n.to_string()),
            )
            .attr(
                minidom::rxml::xml_ncname!("height").to_owned(),
                self.height.map(|n| n.to_string()),
            )
            .build()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xep0264_preserves_optional_attributes_and_encrypted_uris() {
        for xml in [
            "<thumbnail xmlns='urn:xmpp:thumbs:1' uri='https://files.example.org/thumb'/>",
            "<thumbnail xmlns='urn:xmpp:thumbs:1' uri='aesgcm://files.example.org/preview#8c3d050e9386ec173861778f68e9af38a97aaf82faa4063b4d0878a61261534410c8a84331eaac851759f587' media-type='image/webp' width='120' height='80'/>",
        ] {
            let el = xml.parse::<Element>().expect("fixture");
            let thumbnail = Thumbnail::parse(&el).expect("thumbnail");
            assert_eq!(thumbnail.to_element(), el);
        }
    }

    #[test]
    fn xep0264_encrypted_thumbnail_requires_a_valid_target_and_secret() {
        let hex = "ab".repeat(44);
        let signed = format!("aesgcm://files.example.org/t?sig=a%2Bb&n=2#{hex}");
        let uri = ThumbnailUri::try_from(signed.clone()).expect("signed URI");
        assert_eq!(uri.as_str(), signed);
        assert_eq!(format!("{uri:?}"), "ThumbnailUri([redacted])");
        for bad in [
            format!("{signed}0"),
            signed[..signed.len() - 1].to_owned(),
            format!("aesgcm://files.example.org/t#{}z", &hex[1..]),
            format!("aesgcm://files.example.org/t##{hex}"),
            format!("aesgcm:///files.example.org/t#{hex}"),
            format!("aesgcm://@files.example.org/t#{hex}"),
            format!("aesgcm://x:y@files.example.org/t#{hex}"),
            format!("aesgcm://files.example.org/t x#{hex}"),
            format!("aesgcm://files.example.org/t\\x#{hex}"),
            format!("AESGCM://files.example.org/t#{hex}"),
        ] {
            assert!(ThumbnailUri::try_from(bad).is_err());
        }
    }

    #[test]
    fn xep0264_ignores_invalid_and_foreign_thumbnails() {
        for xml in [
            "<thumbnail xmlns='urn:xmpp:file:metadata:0' uri='https://files.example.org/t'/>",
            "<thumbnail xmlns='urn:xmpp:thumbs:1'/>",
            "<thumbnail xmlns='urn:xmpp:thumbs:1' uri='ni:///sha-256;abc'/>",
            "<thumbnail xmlns='urn:xmpp:thumbs:1' uri='http://files.example.org/t'/>",
            "<thumbnail xmlns='urn:xmpp:thumbs:1' uri='https://user:pass@files.example.org/t'/>",
            "<thumbnail xmlns='urn:xmpp:thumbs:1' uri='https://files.example.org/t' width='65536'/>",
            "<thumbnail xmlns='urn:xmpp:thumbs:1' uri='https://files.example.org/t' media-type='image/svg+xml'/>",
        ] {
            assert_eq!(Thumbnail::parse(&xml.parse().expect("fixture")), None);
        }
    }
}
