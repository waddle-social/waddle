//! Publishing a Space's avatar and banner (XEP-0503 0.3.0): the XEP-0084
//! `<metadata/>` of each image is published to the Space node under a fixed
//! item id, and removed by retracting that item. Only the Space's owner may.

use minidom::Element;

use crate::discovery::{CLIENT_NS, PUBSUB_NS};

const AVATAR_METADATA_NS: &str = "urn:xmpp:avatar:metadata";
/// Item id of a Space's avatar.
pub const SPACE_AVATAR_ITEM: &str = "urn:xmpp:spaces:avatar:metadata:0";
/// Item id of a Space's banner.
pub const SPACE_BANNER_ITEM: &str = "urn:xmpp:spaces:banner:metadata:0";

/// Which of a Space's two images.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpaceImageKind {
    /// Shown beside the Space's name.
    Avatar,
    /// A wide image for the Space.
    Banner,
}

impl SpaceImageKind {
    /// The pubsub item id the image is published under.
    #[must_use]
    pub fn item_id(self) -> &'static str {
        match self {
            Self::Avatar => SPACE_AVATAR_ITEM,
            Self::Banner => SPACE_BANNER_ITEM,
        }
    }
}

/// The one XEP-0084 `<info/>` a Space image names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpaceImageInfo {
    /// Where the image can be fetched.
    pub url: String,
    /// `image/*` content type.
    pub content_type: String,
    /// Size in bytes.
    pub bytes: u32,
    /// Hex SHA-1 of the image, XEP-0084's id.
    pub id: String,
}

fn iq(id: &str, to: &str, payload: Element) -> Element {
    Element::builder("iq", CLIENT_NS)
        .attr(minidom::rxml::xml_ncname!("type").to_owned(), "set")
        .attr(minidom::rxml::xml_ncname!("to").to_owned(), to)
        .attr(minidom::rxml::xml_ncname!("id").to_owned(), id)
        .append(payload)
        .build()
}

/// Publish `image` as the avatar or banner of the Space `node` on `to`.
#[must_use]
pub fn build_space_image_publish_iq(
    id: &str,
    to: &str,
    node: &str,
    kind: SpaceImageKind,
    image: &SpaceImageInfo,
) -> Element {
    let info = Element::builder("info", AVATAR_METADATA_NS)
        .attr(
            minidom::rxml::xml_ncname!("bytes").to_owned(),
            image.bytes.to_string(),
        )
        .attr(
            minidom::rxml::xml_ncname!("id").to_owned(),
            image.id.as_str(),
        )
        .attr(
            minidom::rxml::xml_ncname!("type").to_owned(),
            image.content_type.as_str(),
        )
        .attr(
            minidom::rxml::xml_ncname!("url").to_owned(),
            image.url.as_str(),
        )
        .build();
    let item = Element::builder("item", PUBSUB_NS)
        .attr(minidom::rxml::xml_ncname!("id").to_owned(), kind.item_id())
        .append(
            Element::builder("metadata", AVATAR_METADATA_NS)
                .append(info)
                .build(),
        )
        .build();
    let publish = Element::builder("publish", PUBSUB_NS)
        .attr(minidom::rxml::xml_ncname!("node").to_owned(), node)
        .append(item)
        .build();
    iq(
        id,
        to,
        Element::builder("pubsub", PUBSUB_NS)
            .append(publish)
            .build(),
    )
}

/// Remove the avatar or banner of the Space `node` on `to`.
#[must_use]
pub fn build_space_image_retract_iq(
    id: &str,
    to: &str,
    node: &str,
    kind: SpaceImageKind,
) -> Element {
    let item = Element::builder("item", PUBSUB_NS)
        .attr(minidom::rxml::xml_ncname!("id").to_owned(), kind.item_id())
        .build();
    let retract = Element::builder("retract", PUBSUB_NS)
        .attr(minidom::rxml::xml_ncname!("node").to_owned(), node)
        .append(item)
        .build();
    iq(
        id,
        to,
        Element::builder("pubsub", PUBSUB_NS)
            .append(retract)
            .build(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn image() -> SpaceImageInfo {
        SpaceImageInfo {
            url: "https://upload.example.org/a.png".into(),
            content_type: "image/png".into(),
            bytes: 10,
            id: "abc".into(),
        }
    }

    #[test]
    fn publish_names_the_item_and_its_one_info() {
        let iq = build_space_image_publish_iq(
            "1",
            "spaces.example.org",
            "general",
            SpaceImageKind::Banner,
            &image(),
        );
        let publish = iq
            .get_child("pubsub", PUBSUB_NS)
            .unwrap()
            .get_child("publish", PUBSUB_NS)
            .unwrap();
        assert_eq!(publish.attr("node"), Some("general"));
        let item = publish.get_child("item", PUBSUB_NS).unwrap();
        assert_eq!(item.attr("id"), Some(SPACE_BANNER_ITEM));
        let info = item
            .get_child("metadata", AVATAR_METADATA_NS)
            .unwrap()
            .get_child("info", AVATAR_METADATA_NS)
            .unwrap();
        assert_eq!(info.attr("url"), Some("https://upload.example.org/a.png"));
        assert_eq!(info.attr("bytes"), Some("10"));
        assert_eq!(info.attr("type"), Some("image/png"));
    }

    #[test]
    fn retract_names_only_the_item() {
        let iq = build_space_image_retract_iq(
            "2",
            "spaces.example.org",
            "general",
            SpaceImageKind::Avatar,
        );
        let retract = iq
            .get_child("pubsub", PUBSUB_NS)
            .unwrap()
            .get_child("retract", PUBSUB_NS)
            .unwrap();
        assert_eq!(
            retract.get_child("item", PUBSUB_NS).unwrap().attr("id"),
            Some(SPACE_AVATAR_ITEM)
        );
    }
}
