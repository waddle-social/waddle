//! XEP-0264 thumbnail metadata shared by the client and server.

use crate::link_preview::PreviewImageMediaType;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use minidom::Element;
use serde::{Deserialize, Serialize};
use url::Url;

/// Namespace for XEP-0264 thumbnail elements.
pub const NS_THUMBNAILS: &str = "urn:xmpp:thumbs:1";

/// A secure download URL or an RFC 6920 SHA-256 reference to a file in the message.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "String")]
pub struct ThumbnailUri(String);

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
        let valid = if let Some(hash) = value.strip_prefix("ni:///sha-256;") {
            hash.len() == 43
                && URL_SAFE_NO_PAD
                    .decode(hash)
                    .is_ok_and(|digest| digest.len() == 32)
        } else {
            value
                .get(..8)
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case("https://"))
                && !value.contains(|c: char| c.is_control() || c.is_whitespace() || c == '\\')
                && Url::parse(&value).is_ok_and(|url| {
                    url.scheme() == "https"
                        && url.has_host()
                        && url.username().is_empty()
                        && url.password().is_none()
                })
        };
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
    fn xep0264_preserves_optional_attributes_and_hash_references() {
        for xml in [
            "<thumbnail xmlns='urn:xmpp:thumbs:1' uri='https://files.example.org/thumb'/>",
            "<thumbnail xmlns='urn:xmpp:thumbs:1' uri='ni:///sha-256;47DEQpj8HBSa-_TImW-5JCeuQeRkm5NMpJWZG3hSuFU' media-type='image/webp' width='120' height='80'/>",
        ] {
            let el = xml.parse::<Element>().expect("fixture");
            let thumbnail = Thumbnail::parse(&el).expect("thumbnail");
            assert_eq!(thumbnail.to_element(), el);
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
