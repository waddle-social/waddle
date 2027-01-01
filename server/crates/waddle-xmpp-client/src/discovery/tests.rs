use jid::BareJid;
use minidom::Element;

use crate::messaging::{MucAffiliation, MucRole};

use super::{
    build_disco_info_iq, build_muc_admin_affiliation_list_iq, build_muc_admin_affiliation_set_iq,
    build_muc_admin_role_set_iq, build_roster_get_iq, build_user_search_form_iq,
    build_user_search_iq, build_waddle_inbox_mark_read_iq, parse_disco_info_result,
    parse_disco_items_result, parse_muc_admin_affiliation_query, parse_roster_result,
    parse_space_channels_result, parse_upload_slot, parse_user_search_form,
    parse_user_search_result, room_bots_from_disco_items, space_from_disco_item, DiscoDataField,
    DiscoDataForm, DiscoIdentity, DiscoInfoResult, DiscoItem, DiscoveredChannel,
    DiscoveredChannelType, MucAdminAffiliationItem, RoomBot, SpaceNode, UserSearchQuery,
    WaddleInboxMarkRead, BOOKMARKS_NS, CLIENT_NS, DATA_FORMS_NS, DISCO_INFO_NS, DISCO_ITEMS_NS,
    MUC_ADMIN_NS, MUC_NS, NODE_WADDLE_ROOM_BOTS, PUBSUB_METADATA_FORM_TYPE, PUBSUB_NS, ROSTER_NS,
    SPACES_NS, STANDALONE_SPACE_ID, UPLOAD_NS, USER_SEARCH_NS, WADDLE_GROUP_DM_FEATURE_NS,
    WADDLE_INBOX_NS, WADDLE_ROOM_METADATA_FORM_TYPE,
};
use super::{
    lists_room_service, resolve_component_services, resolve_room_call_service, room_service_host,
    MUJI_NS, PUSH_NS, SOCIAL_FEED_NS,
};

#[test]
fn parse_disco_info_result_extracts_features() {
    let iq = Element::builder("iq", CLIENT_NS)
        .attr(minidom::rxml::xml_ncname!("type").to_owned(), "result")
        .append(
            Element::builder("query", DISCO_INFO_NS)
                .append(
                    Element::builder("feature", DISCO_INFO_NS)
                        .attr(minidom::rxml::xml_ncname!("var").to_owned(), UPLOAD_NS)
                        .build(),
                )
                .append(
                    Element::builder("feature", DISCO_INFO_NS)
                        .attr(
                            minidom::rxml::xml_ncname!("var").to_owned(),
                            "jabber:iq:version",
                        )
                        .build(),
                )
                .build(),
        )
        .build();

    let result = parse_disco_info_result(&iq, "upload.example.com").unwrap();
    assert_eq!(result.jid, "upload.example.com");
    assert!(result.has_feature(UPLOAD_NS));
    assert!(result.has_feature("jabber:iq:version"));
    assert!(!result.has_feature("urn:xmpp:nonexistent"));
}

#[test]
fn parse_disco_info_result_extracts_data_form_metadata() {
    let iq = Element::builder("iq", CLIENT_NS)
        .attr(minidom::rxml::xml_ncname!("type").to_owned(), "result")
        .append(
            Element::builder("query", DISCO_INFO_NS)
                .append(
                    Element::builder("x", DATA_FORMS_NS)
                        .attr(minidom::rxml::xml_ncname!("type").to_owned(), "result")
                        .append(
                            Element::builder("field", DATA_FORMS_NS)
                                .attr(minidom::rxml::xml_ncname!("var").to_owned(), "FORM_TYPE")
                                .attr(minidom::rxml::xml_ncname!("type").to_owned(), "hidden")
                                .append(
                                    Element::builder("value", DATA_FORMS_NS)
                                        .append(PUBSUB_METADATA_FORM_TYPE)
                                        .build(),
                                )
                                .build(),
                        )
                        .append(
                            Element::builder("field", DATA_FORMS_NS)
                                .attr(minidom::rxml::xml_ncname!("var").to_owned(), "pubsub#type")
                                .append(
                                    Element::builder("value", DATA_FORMS_NS)
                                        .append(SPACES_NS)
                                        .build(),
                                )
                                .build(),
                        )
                        .append(
                            Element::builder("field", DATA_FORMS_NS)
                                .attr(minidom::rxml::xml_ncname!("var").to_owned(), "pubsub#title")
                                .append(
                                    Element::builder("value", DATA_FORMS_NS)
                                        .append("Engineering")
                                        .build(),
                                )
                                .build(),
                        )
                        .build(),
                )
                .append(
                    Element::builder("x", DATA_FORMS_NS)
                        .attr(minidom::rxml::xml_ncname!("type").to_owned(), "result")
                        .append(
                            Element::builder("field", DATA_FORMS_NS)
                                .attr(minidom::rxml::xml_ncname!("var").to_owned(), "FORM_TYPE")
                                .attr(minidom::rxml::xml_ncname!("type").to_owned(), "hidden")
                                .append(
                                    Element::builder("value", DATA_FORMS_NS)
                                        .append("http://jabber.org/protocol/muc#roominfo")
                                        .build(),
                                )
                                .build(),
                        )
                        .append(
                            Element::builder("field", DATA_FORMS_NS)
                                .attr(
                                    minidom::rxml::xml_ncname!("var").to_owned(),
                                    "muc#roominfo_description",
                                )
                                .append(
                                    Element::builder("value", DATA_FORMS_NS)
                                        .append("Project discussion")
                                        .build(),
                                )
                                .build(),
                        )
                        .build(),
                )
                .build(),
        )
        .build();

    let result = parse_disco_info_result(&iq, "spaces.example.com").unwrap();

    assert!(result.has_form_value(PUBSUB_METADATA_FORM_TYPE, "pubsub#type", SPACES_NS));
    assert_eq!(
        result.form_value(PUBSUB_METADATA_FORM_TYPE, "pubsub#title"),
        Some("Engineering")
    );
    assert_eq!(
        result.form_value(
            "http://jabber.org/protocol/muc#roominfo",
            "muc#roominfo_description"
        ),
        Some("Project discussion")
    );
}

#[test]
fn parse_disco_info_result_extracts_identities() {
    let iq = Element::builder("iq", CLIENT_NS)
        .attr(minidom::rxml::xml_ncname!("type").to_owned(), "result")
        .append(
            Element::builder("query", DISCO_INFO_NS)
                .append(
                    Element::builder("identity", DISCO_INFO_NS)
                        .attr(minidom::rxml::xml_ncname!("category").to_owned(), "store")
                        .attr(minidom::rxml::xml_ncname!("type").to_owned(), "file")
                        .attr(
                            minidom::rxml::xml_ncname!("name").to_owned(),
                            "HTTP File Upload",
                        )
                        .build(),
                )
                .build(),
        )
        .build();

    let result = parse_disco_info_result(&iq, "upload.example.com").unwrap();
    assert_eq!(result.identities.len(), 1);
    let id = &result.identities[0];
    assert_eq!(id.category, "store");
    assert_eq!(id.identity_type, "file");
    assert_eq!(id.name.as_deref(), Some("HTTP File Upload"));
}

#[test]
fn parse_disco_items_result_extracts_items() {
    let iq = Element::builder("iq", CLIENT_NS)
        .attr(minidom::rxml::xml_ncname!("type").to_owned(), "result")
        .append(
            Element::builder("query", DISCO_ITEMS_NS)
                .append(
                    Element::builder("item", DISCO_ITEMS_NS)
                        .attr(
                            minidom::rxml::xml_ncname!("jid").to_owned(),
                            "upload.example.com",
                        )
                        .attr(
                            minidom::rxml::xml_ncname!("name").to_owned(),
                            "Upload Service",
                        )
                        .build(),
                )
                .append(
                    Element::builder("item", DISCO_ITEMS_NS)
                        .attr(
                            minidom::rxml::xml_ncname!("jid").to_owned(),
                            "muc.example.com",
                        )
                        .build(),
                )
                .build(),
        )
        .build();

    let items = parse_disco_items_result(&iq).unwrap();
    assert_eq!(items.len(), 2);
    assert_eq!(items[0].jid, "upload.example.com");
    assert_eq!(items[0].name.as_deref(), Some("Upload Service"));
    assert_eq!(items[1].jid, "muc.example.com");
    assert!(items[1].name.is_none());
}

#[test]
fn room_bots_parse_bare_jid_items_from_the_bots_node() {
    let item = |jid: &str, name: Option<&str>, node: Option<&str>| DiscoItem {
        jid: jid.to_owned(),
        name: name.map(str::to_owned),
        node: node.map(str::to_owned),
    };
    let bots = room_bots_from_disco_items(vec![
        item("polls@extensions.example.com", Some("Polls"), None),
        item("echo@extensions.example.com", None, None),
        item("echo@extensions.example.com/bot", None, None),
        item("polls@extensions.example.com", None, Some("some-node")),
    ]);
    assert_eq!(
        bots,
        [
            RoomBot {
                jid: "polls@extensions.example.com".parse().expect("jid"),
                name: Some("Polls".to_owned()),
            },
            RoomBot {
                jid: "echo@extensions.example.com".parse().expect("jid"),
                name: None,
            },
        ]
    );
    assert_eq!(NODE_WADDLE_ROOM_BOTS, "urn:waddle:room:bots:0");
}

#[test]
fn space_from_disco_item_requires_spaces_metadata() {
    let spaces_jid: BareJid = "spaces.example.com".parse().expect("spaces jid");
    let item = DiscoItem {
        jid: "spaces.example.com".to_string(),
        name: Some("Node Name".to_string()),
        node: Some("engineering".to_string()),
    };
    let space_info = DiscoInfoResult {
        jid: "spaces.example.com".to_string(),
        node: Some("engineering".to_string()),
        identities: vec![],
        features: vec![],
        forms: vec![DiscoDataForm {
            form_type: Some(PUBSUB_METADATA_FORM_TYPE.to_string()),
            fields: vec![
                DiscoDataField {
                    var: "FORM_TYPE".to_string(),
                    values: vec![PUBSUB_METADATA_FORM_TYPE.to_string()],
                },
                DiscoDataField {
                    var: "pubsub#type".to_string(),
                    values: vec![SPACES_NS.to_string()],
                },
                DiscoDataField {
                    var: "pubsub#title".to_string(),
                    values: vec!["Engineering".to_string()],
                },
                DiscoDataField {
                    var: "pubsub#description".to_string(),
                    values: vec!["Build systems".to_string()],
                },
            ],
        }],
    };
    let other_info = DiscoInfoResult {
        forms: vec![],
        ..space_info.clone()
    };
    let missing_node_info = DiscoInfoResult {
        node: None,
        ..space_info.clone()
    };

    let space = space_from_disco_item(&spaces_jid, item.clone(), &space_info).unwrap();

    assert_eq!(space.id.as_str(), "engineering");
    assert_eq!(space.name, "Engineering");
    assert_eq!(space.description.as_deref(), Some("Build systems"));

    assert!(space_from_disco_item(&spaces_jid, item.clone(), &other_info).is_none());
    assert!(space_from_disco_item(&spaces_jid, item, &missing_node_info).is_none());
}

#[test]
fn pubsub_items_parse_bookmark_channels_and_ignore_non_conference_payloads() {
    let space_id = SpaceNode::try_new("general").expect("space node");
    let iq = Element::builder("iq", CLIENT_NS)
        .attr(minidom::rxml::xml_ncname!("type").to_owned(), "result")
        .append(
            Element::builder("pubsub", PUBSUB_NS)
                .append(
                    Element::builder("items", PUBSUB_NS)
                        .attr(minidom::rxml::xml_ncname!("node").to_owned(), "general")
                        .append(
                            Element::builder("item", PUBSUB_NS)
                                .attr(
                                    minidom::rxml::xml_ncname!("id").to_owned(),
                                    "urn:xmpp:spaces:avatar:metadata:0",
                                )
                                .append(
                                    Element::builder("metadata", "urn:xmpp:avatar:metadata")
                                        .build(),
                                )
                                .build(),
                        )
                        .append(
                            Element::builder("item", PUBSUB_NS)
                                .attr(
                                    minidom::rxml::xml_ncname!("id").to_owned(),
                                    "chat@muc.example.com",
                                )
                                .append(
                                    Element::builder("conference", BOOKMARKS_NS)
                                        .attr(minidom::rxml::xml_ncname!("name").to_owned(), "Chat")
                                        .attr(
                                            minidom::rxml::xml_ncname!("autojoin").to_owned(),
                                            "true",
                                        )
                                        .build(),
                                )
                                .build(),
                        )
                        .append(
                            Element::builder("item", PUBSUB_NS)
                                .attr(minidom::rxml::xml_ncname!("id").to_owned(), "not-a-room")
                                .append(
                                    Element::builder("note", "urn:example:note")
                                        .append("ignore me")
                                        .build(),
                                )
                                .build(),
                        )
                        .build(),
                )
                .build(),
        )
        .build();

    let channels = parse_space_channels_result(&iq, &space_id).expect("channels");

    assert_eq!(channels.len(), 1);
    assert_eq!(channels[0].id, "general::chat@muc.example.com");
    assert_eq!(
        channels[0].room_jid,
        "chat@muc.example.com".parse::<BareJid>().expect("room jid")
    );
    assert_eq!(channels[0].name, "Chat");
    assert_eq!(channels[0].channel_type, DiscoveredChannelType::Text);
    assert_eq!(channels[0].position, 0);
    assert_eq!(channels[0].space_id.as_str(), "general");
    // The space bookmark's own autojoin attr is honoured (web parity);
    // user-PEP stamping and group-DM detection happen later.
    assert!(channels[0].autojoin);
    assert!(channels[0].bookmark_name.is_none());
    assert!(!channels[0].is_group_dm);
}

#[test]
fn space_channel_autojoin_defaults_to_false_when_attr_absent() {
    // XEP-0402 §2.2 default (web parity: `bookmark.autojoin ?? false`).
    let space_id = SpaceNode::try_new("general").expect("space node");
    let iq = Element::builder("iq", CLIENT_NS)
        .attr(minidom::rxml::xml_ncname!("type").to_owned(), "result")
        .append(
            Element::builder("pubsub", PUBSUB_NS)
                .append(
                    Element::builder("items", PUBSUB_NS)
                        .attr(minidom::rxml::xml_ncname!("node").to_owned(), "general")
                        .append(
                            Element::builder("item", PUBSUB_NS)
                                .attr(
                                    minidom::rxml::xml_ncname!("id").to_owned(),
                                    "quiet@muc.example.com",
                                )
                                .append(Element::builder("conference", BOOKMARKS_NS).build())
                                .build(),
                        )
                        .build(),
                )
                .build(),
        )
        .build();

    let channels = parse_space_channels_result(&iq, &space_id).expect("channels");
    assert_eq!(channels.len(), 1);
    assert!(!channels[0].autojoin);
}

#[test]
fn discovered_channel_type_parses_waddle_metadata_values() {
    assert_eq!(
        DiscoveredChannelType::from_metadata("text"),
        Some(DiscoveredChannelType::Text)
    );
    assert_eq!(
        DiscoveredChannelType::from_metadata("announcement"),
        Some(DiscoveredChannelType::Announcement)
    );
    assert_eq!(
        DiscoveredChannelType::from_metadata("forum"),
        Some(DiscoveredChannelType::Forum)
    );
    assert_eq!(DiscoveredChannelType::from_metadata("unknown"), None);
}

#[test]
fn parse_upload_slot_extracts_urls_and_headers() {
    let iq = Element::builder("iq", CLIENT_NS)
        .attr(minidom::rxml::xml_ncname!("type").to_owned(), "result")
        .append(
            Element::builder("slot", UPLOAD_NS)
                .append(
                    Element::builder("put", UPLOAD_NS)
                        .attr(
                            minidom::rxml::xml_ncname!("url").to_owned(),
                            "https://example.com/upload/file.jpg",
                        )
                        .append(
                            Element::builder("header", UPLOAD_NS)
                                .attr(
                                    minidom::rxml::xml_ncname!("name").to_owned(),
                                    "Authorization",
                                )
                                .append("Bearer token123")
                                .build(),
                        )
                        .append(
                            Element::builder("header", UPLOAD_NS)
                                .attr(minidom::rxml::xml_ncname!("name").to_owned(), "Cookie")
                                .append("session=abc")
                                .build(),
                        )
                        .build(),
                )
                .append(
                    Element::builder("get", UPLOAD_NS)
                        .attr(
                            minidom::rxml::xml_ncname!("url").to_owned(),
                            "https://cdn.example.com/file.jpg",
                        )
                        .build(),
                )
                .build(),
        )
        .build();

    let slot = parse_upload_slot(&iq).unwrap();
    assert_eq!(slot.put_url, "https://example.com/upload/file.jpg");
    assert_eq!(slot.get_url, "https://cdn.example.com/file.jpg");
    assert_eq!(slot.put_headers.len(), 2);
    assert_eq!(
        slot.put_headers[0],
        ("Authorization".to_string(), "Bearer token123".to_string())
    );
    assert_eq!(
        slot.put_headers[1],
        ("Cookie".to_string(), "session=abc".to_string())
    );
}

#[test]
fn parse_upload_slot_no_headers_ok() {
    let iq = Element::builder("iq", CLIENT_NS)
        .attr(minidom::rxml::xml_ncname!("type").to_owned(), "result")
        .append(
            Element::builder("slot", UPLOAD_NS)
                .append(
                    Element::builder("put", UPLOAD_NS)
                        .attr(
                            minidom::rxml::xml_ncname!("url").to_owned(),
                            "https://example.com/upload/file.jpg",
                        )
                        .build(),
                )
                .append(
                    Element::builder("get", UPLOAD_NS)
                        .attr(
                            minidom::rxml::xml_ncname!("url").to_owned(),
                            "https://cdn.example.com/file.jpg",
                        )
                        .build(),
                )
                .build(),
        )
        .build();

    let slot = parse_upload_slot(&iq).unwrap();
    assert_eq!(slot.put_url, "https://example.com/upload/file.jpg");
    assert_eq!(slot.get_url, "https://cdn.example.com/file.jpg");
    assert!(slot.put_headers.is_empty());
}

#[test]
fn disco_info_result_has_feature_check() {
    let result = DiscoInfoResult {
        jid: "example.com".to_string(),
        node: None,
        identities: vec![],
        features: vec![UPLOAD_NS.to_string(), "jabber:iq:ping".to_string()],
        forms: vec![],
    };
    assert!(result.has_feature(UPLOAD_NS));
    assert!(result.has_feature("jabber:iq:ping"));
    assert!(!result.has_feature("urn:xmpp:nonexistent"));
}

#[test]
fn build_waddle_inbox_mark_read_supports_thread() {
    let iq = build_waddle_inbox_mark_read_iq(
        "me@example.com",
        &WaddleInboxMarkRead {
            partner: "room@muc.example.com".to_string(),
            thread: Some("thread-42".to_string()),
        },
    );
    let mark_read = iq
        .get_child("mark-read", WADDLE_INBOX_NS)
        .expect("mark-read");
    assert_eq!(mark_read.attr("partner"), Some("room@muc.example.com"));
    assert_eq!(mark_read.attr("thread"), Some("thread-42"));
}

#[test]
fn build_and_parse_roster_result() {
    let get = build_roster_get_iq(None, Some("ver-1"));
    let query = get.get_child("query", ROSTER_NS).expect("roster query");
    assert_eq!(query.attr("ver"), Some("ver-1"));

    let result = Element::builder("iq", CLIENT_NS)
        .attr(minidom::rxml::xml_ncname!("type").to_owned(), "result")
        .append(
            Element::builder("query", ROSTER_NS)
                .attr(minidom::rxml::xml_ncname!("ver").to_owned(), "ver-2")
                .append(
                    Element::builder("item", ROSTER_NS)
                        .attr(
                            minidom::rxml::xml_ncname!("jid").to_owned(),
                            "alice@example.com",
                        )
                        .attr(minidom::rxml::xml_ncname!("name").to_owned(), "Alice")
                        .attr(
                            minidom::rxml::xml_ncname!("subscription").to_owned(),
                            "both",
                        )
                        .append(
                            Element::builder("group", ROSTER_NS)
                                .append("Friends")
                                .build(),
                        )
                        .build(),
                )
                .build(),
        )
        .build();
    let parsed = parse_roster_result(&result).expect("parse roster");
    assert_eq!(parsed.ver.as_deref(), Some("ver-2"));
    assert_eq!(parsed.items.len(), 1);
    assert_eq!(parsed.items[0].jid.to_string(), "alice@example.com");
    assert_eq!(parsed.items[0].name.as_deref(), Some("Alice"));
}

#[test]
fn build_and_parse_user_search_queries() {
    let form_iq = build_user_search_form_iq("localhost");
    assert!(form_iq.get_child("query", USER_SEARCH_NS).is_some());

    let search_iq = build_user_search_iq(
        "localhost",
        &UserSearchQuery {
            nick: Some("admin".to_string()),
            email: None,
            first: None,
            last: None,
        },
    );
    assert_eq!(
        search_iq
            .get_child("query", USER_SEARCH_NS)
            .and_then(|query| query.get_child("nick", USER_SEARCH_NS))
            .map(|child| child.text()),
        Some("admin".to_string())
    );

    let form_result = Element::builder("iq", CLIENT_NS)
        .attr(minidom::rxml::xml_ncname!("type").to_owned(), "result")
        .append(
            Element::builder("query", USER_SEARCH_NS)
                .append(
                    Element::builder("instructions", USER_SEARCH_NS)
                        .append("Search users")
                        .build(),
                )
                .append(Element::builder("nick", USER_SEARCH_NS).build())
                .append(Element::builder("email", USER_SEARCH_NS).build())
                .build(),
        )
        .build();
    let parsed_form = parse_user_search_form(&form_result).expect("parse form");
    assert_eq!(parsed_form.instructions.as_deref(), Some("Search users"));
    assert_eq!(parsed_form.fields, vec!["nick", "email"]);

    let result = Element::builder("iq", CLIENT_NS)
        .attr(minidom::rxml::xml_ncname!("type").to_owned(), "result")
        .append(
            Element::builder("query", USER_SEARCH_NS)
                .append(
                    Element::builder("item", USER_SEARCH_NS)
                        .attr(
                            minidom::rxml::xml_ncname!("jid").to_owned(),
                            "admin@localhost",
                        )
                        .append(
                            Element::builder("nick", USER_SEARCH_NS)
                                .append("admin")
                                .build(),
                        )
                        .append(
                            Element::builder("email", USER_SEARCH_NS)
                                .append("admin@localhost")
                                .build(),
                        )
                        .build(),
                )
                .build(),
        )
        .build();
    let parsed = parse_user_search_result(&result).expect("parse search result");
    assert_eq!(parsed.items[0].jid, "admin@localhost");
    assert_eq!(parsed.items[0].nick.as_deref(), Some("admin"));
}

#[test]
fn build_and_parse_muc_admin_affiliation_queries() {
    let list = build_muc_admin_affiliation_list_iq("room@muc.example.com", MucAffiliation::Member);
    assert_eq!(list.attr("type"), Some("get"));
    assert_eq!(
        list.get_child("query", MUC_ADMIN_NS)
            .and_then(|query| query.get_child("item", MUC_ADMIN_NS))
            .and_then(|item| item.attr("affiliation")),
        Some("member")
    );

    let set = build_muc_admin_affiliation_set_iq(
        "room@muc.example.com",
        &[MucAdminAffiliationItem {
            jid: Some("alice@example.com".to_string()),
            nick: None,
            affiliation: Some(MucAffiliation::Admin),
            reason: Some("promoted".to_string()),
        }],
    );
    let parsed = parse_muc_admin_affiliation_query(&set).expect("parse admin set");
    assert_eq!(parsed.len(), 1);
    assert_eq!(parsed[0].jid.as_deref(), Some("alice@example.com"));
    assert_eq!(parsed[0].affiliation, Some(MucAffiliation::Admin));
    assert_eq!(parsed[0].reason.as_deref(), Some("promoted"));
}

#[test]
fn build_muc_admin_role_set_iq_matches_xep0045_kick_shape() {
    // XEP-0045 §8.2 example 91: kick = <item nick='…' role='none'>
    // with an optional <reason/>, sent as IQ-set to the room.
    let kick = build_muc_admin_role_set_iq(
        "room@muc.example.com",
        "pistol",
        MucRole::None,
        Some("Avaunt, you cullion!"),
    );
    assert_eq!(kick.attr("type"), Some("set"));
    assert_eq!(kick.attr("to"), Some("room@muc.example.com"));
    let item = kick
        .get_child("query", MUC_ADMIN_NS)
        .and_then(|query| query.get_child("item", MUC_ADMIN_NS))
        .expect("item");
    assert_eq!(item.attr("nick"), Some("pistol"));
    assert_eq!(item.attr("role"), Some("none"));
    assert_eq!(item.attr("jid"), None);
    assert_eq!(item.attr("affiliation"), None);
    assert_eq!(
        item.get_child("reason", MUC_ADMIN_NS).map(Element::text),
        Some("Avaunt, you cullion!".to_string())
    );
}

#[test]
fn build_muc_admin_role_set_iq_omits_empty_reason() {
    let kick = build_muc_admin_role_set_iq("room@muc.example.com", "pistol", MucRole::None, None);
    let item = kick
        .get_child("query", MUC_ADMIN_NS)
        .and_then(|query| query.get_child("item", MUC_ADMIN_NS))
        .expect("item");
    assert!(item.get_child("reason", MUC_ADMIN_NS).is_none());
}

// ── Component service resolution ─────────────────────────────────────

fn info(jid: &str, features: &[&str], identities: &[(&str, &str)]) -> DiscoInfoResult {
    DiscoInfoResult {
        jid: jid.to_string(),
        node: None,
        identities: identities
            .iter()
            .map(|(category, identity_type)| DiscoIdentity {
                category: (*category).to_string(),
                identity_type: (*identity_type).to_string(),
                name: None,
            })
            .collect(),
        features: features.iter().map(|f| (*f).to_string()).collect(),
        forms: Vec::new(),
    }
}

fn bare(jid: &str) -> BareJid {
    jid.parse().expect("test JID parses")
}

fn listed(entries: &[(&str, Option<DiscoInfoResult>)]) -> Vec<(BareJid, Option<DiscoInfoResult>)> {
    entries
        .iter()
        .map(|(jid, info)| (bare(jid), info.clone()))
        .collect()
}

fn waddle_listing(domain: &str) -> Vec<(BareJid, Option<DiscoInfoResult>)> {
    let muc = format!("muc.{domain}");
    let spaces = format!("spaces.{domain}");
    let push = format!("push.{domain}");
    let community = format!("community.{domain}");
    let extensions = format!("extensions.{domain}");
    let calls = format!("calls.{domain}");
    listed(&[
        (&muc, Some(info(&muc, &[MUC_NS], &[("conference", "text")]))),
        (
            &spaces,
            Some(info(
                &spaces,
                &[SPACES_NS, PUBSUB_NS],
                &[("pubsub", "service")],
            )),
        ),
        (
            &community,
            Some(info(
                &community,
                &[PUBSUB_NS, SOCIAL_FEED_NS],
                &[("pubsub", "service")],
            )),
        ),
        (
            &extensions,
            Some(info(&extensions, &[PUBSUB_NS], &[("pubsub", "service")])),
        ),
        (
            &push,
            Some(info(&push, &[PUBSUB_NS, PUSH_NS], &[("pubsub", "push")])),
        ),
        (
            &calls,
            Some(info(&calls, &[MUJI_NS], &[("conference", "audio-video")])),
        ),
    ])
}

#[test]
fn resolve_component_services_picks_each_advertised_service() {
    let items = waddle_listing("rawkode.chat");
    let resolved = resolve_component_services("rawkode.chat", Some(&items)).expect("resolves");
    assert_eq!(resolved.muc, bare("muc.rawkode.chat"));
    assert_eq!(resolved.spaces, bare("spaces.rawkode.chat"));
    assert_eq!(resolved.push, Some(bare("push.rawkode.chat")));
    assert_eq!(resolved.community, Some(bare("community.rawkode.chat")));
    assert_eq!(resolved.calls, Some(bare("calls.rawkode.chat")));
    assert_eq!(resolved.home_services.muc, Some(bare("muc.rawkode.chat")));
    assert_eq!(
        resolved.home_services.spaces,
        Some(bare("spaces.rawkode.chat"))
    );
}

#[test]
fn resolve_component_services_uses_listed_addresses_not_conventional_names() {
    // A deployment that names its components differently is followed, not guessed.
    let items = listed(&[
        (
            "rooms.example.org",
            Some(info("rooms.example.org", &[MUC_NS], &[])),
        ),
        (
            "notify.example.org",
            Some(info(
                "notify.example.org",
                &[PUSH_NS],
                &[("pubsub", "push")],
            )),
        ),
        (
            "feed.example.org",
            Some(info("feed.example.org", &[SOCIAL_FEED_NS], &[])),
        ),
        (
            "av.example.org",
            Some(info(
                "av.example.org",
                &[MUJI_NS],
                &[("conference", "audio-video")],
            )),
        ),
    ]);
    let resolved = resolve_component_services("example.org", Some(&items)).expect("resolves");
    assert_eq!(resolved.muc, bare("rooms.example.org"));
    assert_eq!(resolved.push, Some(bare("notify.example.org")));
    assert_eq!(resolved.community, Some(bare("feed.example.org")));
    assert_eq!(resolved.calls, Some(bare("av.example.org")));
}

#[test]
fn resolve_component_services_falls_back_only_when_discovery_says_nothing() {
    let resolved = resolve_component_services("waddle.test", None).expect("resolves");
    assert_eq!(resolved.muc, bare("muc.waddle.test"));
    assert_eq!(resolved.spaces, bare("spaces.waddle.test"));
    assert_eq!(resolved.push, Some(bare("push.waddle.test")));
    assert_eq!(resolved.community, Some(bare("community.waddle.test")));
    assert_eq!(resolved.calls, Some(bare("calls.waddle.test")));
    assert_eq!(resolved.home_services.muc, None);
    assert_eq!(resolved.home_services.spaces, None);
    assert!(resolved.home_services.components.is_empty());
}

#[test]
fn resolve_component_services_reports_services_the_listing_lacks() {
    // Only MUC listed: MUC and Spaces keep their conventional fallback, but
    // the deployment plainly has no push, community or call service.
    let items = listed(&[(
        "muc.waddle.test",
        Some(info("muc.waddle.test", &[MUC_NS], &[])),
    )]);
    let resolved = resolve_component_services("waddle.test", Some(&items)).expect("resolves");
    assert_eq!(resolved.muc, bare("muc.waddle.test"));
    assert_eq!(resolved.spaces, bare("spaces.waddle.test"));
    assert_eq!(resolved.push, None);
    assert_eq!(resolved.community, None);
    assert_eq!(resolved.calls, None);
}

#[test]
fn resolve_component_services_keeps_a_listed_conventional_service_whose_info_failed() {
    let items = listed(&[
        (
            "muc.waddle.test",
            Some(info("muc.waddle.test", &[MUC_NS], &[])),
        ),
        ("calls.waddle.test", None),
        ("other.waddle.test", None),
    ]);
    let resolved = resolve_component_services("waddle.test", Some(&items)).expect("resolves");
    assert_eq!(resolved.calls, Some(bare("calls.waddle.test")));
    // `push.waddle.test` was not listed, so an unrelated failure does not invent it.
    assert_eq!(resolved.push, None);
}

#[test]
fn resolve_component_services_accepts_conference_identity_as_muc_fallback() {
    // Legacy XEP-0045 deployments often advertise the MUC component
    // only by identity, not feature URI.
    let items = listed(&[(
        "rooms.legacy.test",
        Some(info("rooms.legacy.test", &[], &[("conference", "text")])),
    )]);
    let resolved = resolve_component_services("legacy.test", Some(&items)).expect("resolves");
    assert_eq!(resolved.muc, bare("rooms.legacy.test"));
    assert_eq!(resolved.home_services.muc, Some(bare("rooms.legacy.test")));
}

#[test]
fn resolve_component_services_does_not_confirm_a_mixer_with_the_muc_feature() {
    let items = listed(&[(
        "calls.waddle.test",
        Some(info(
            "calls.waddle.test",
            &[MUC_NS],
            &[("conference", "audio-video")],
        )),
    )]);
    let resolved = resolve_component_services("waddle.test", Some(&items)).expect("resolves");
    assert_eq!(resolved.home_services.muc, None);
}

#[test]
fn resolve_component_services_never_takes_the_call_mixer_for_the_muc_service() {
    let items = listed(&[
        (
            "calls.waddle.test",
            Some(info(
                "calls.waddle.test",
                &[MUC_NS, MUJI_NS],
                &[("conference", "audio-video")],
            )),
        ),
        (
            "muc.waddle.test",
            Some(info(
                "muc.waddle.test",
                &[MUC_NS],
                &[("conference", "text")],
            )),
        ),
    ]);
    let resolved = resolve_component_services("waddle.test", Some(&items)).expect("resolves");
    assert_eq!(resolved.muc, bare("muc.waddle.test"));
    assert_eq!(resolved.calls, Some(bare("calls.waddle.test")));
}

#[test]
fn resolve_component_services_does_not_pick_generic_pubsub_as_spaces_push_or_community() {
    // Waddle's extensions component is also pubsub; only the explicit
    // XEP-0503 feature, the XEP-0357 identity and the XEP-0472 feature count.
    let items = listed(&[(
        "pubsub.waddle.test",
        Some(info(
            "pubsub.waddle.test",
            &[PUBSUB_NS],
            &[("pubsub", "service")],
        )),
    )]);
    let resolved = resolve_component_services("waddle.test", Some(&items)).expect("resolves");
    assert_eq!(resolved.spaces, bare("spaces.waddle.test"));
    assert_eq!(resolved.push, None);
    assert_eq!(resolved.community, None);
}

#[test]
fn resolve_component_services_first_match_wins() {
    let items = listed(&[
        (
            "muc1.waddle.test",
            Some(info("muc1.waddle.test", &[MUC_NS], &[])),
        ),
        (
            "muc2.waddle.test",
            Some(info("muc2.waddle.test", &[MUC_NS], &[])),
        ),
    ]);
    let resolved = resolve_component_services("waddle.test", Some(&items)).expect("resolves");
    assert_eq!(resolved.muc, bare("muc1.waddle.test"));
}

#[test]
fn room_service_host_drops_the_service_label() {
    assert_eq!(
        room_service_host(&bare("chat@muc.waddle.social")).as_deref(),
        Some("waddle.social")
    );
    assert_eq!(room_service_host(&bare("chat@localhost")), None);
}

#[test]
fn lists_room_service_requires_the_room_domain_itself() {
    let room = bare("chat@muc.waddle.social");
    assert!(lists_room_service(
        &[bare("spaces.waddle.social"), bare("muc.waddle.social")],
        &room
    ));
    assert!(!lists_room_service(&[bare("muc.rawkode.chat")], &room));
    assert!(!lists_room_service(
        &[bare("other@muc.waddle.social")],
        &room
    ));
}

#[test]
fn resolve_room_call_service_has_no_fallback() {
    assert_eq!(
        resolve_room_call_service(&waddle_listing("waddle.social")),
        Some(bare("calls.waddle.social"))
    );
    let without_mixer = listed(&[
        (
            "muc.waddle.social",
            Some(info("muc.waddle.social", &[MUC_NS], &[])),
        ),
        ("calls.waddle.social", None),
    ]);
    assert_eq!(resolve_room_call_service(&without_mixer), None);
}

#[cfg(feature = "native")]
mod walks {
    use std::cell::RefCell;
    use std::collections::HashMap;

    use super::*;
    use crate::discovery::{discover_component_services_with, discover_room_call_service_with};

    /// Answers disco#items / disco#info from a fixed table keyed by `to`,
    /// recording every queried address.
    struct FakeDisco {
        items: HashMap<String, Vec<DiscoItem>>,
        infos: HashMap<String, DiscoInfoResult>,
        queried: RefCell<Vec<(String, &'static str)>>,
    }

    impl FakeDisco {
        fn deployment(domain: &str) -> Self {
            let listing = waddle_listing(domain);
            Self {
                items: HashMap::from([(
                    domain.to_string(),
                    listing
                        .iter()
                        .map(|(jid, _)| DiscoItem {
                            jid: jid.to_string(),
                            node: None,
                            name: None,
                        })
                        .collect(),
                )]),
                infos: listing
                    .into_iter()
                    .filter_map(|(jid, info)| Some((jid.to_string(), info?)))
                    .collect(),
                queried: RefCell::new(Vec::new()),
            }
        }

        fn with(mut self, other: FakeDisco) -> Self {
            self.items.extend(other.items);
            self.infos.extend(other.infos);
            self
        }

        fn answer(&self, iq: Element) -> Result<Element, ()> {
            let to = iq.attr("to").unwrap_or_default().to_string();
            if iq.get_child("query", DISCO_ITEMS_NS).is_some() {
                self.queried.borrow_mut().push((to.clone(), "items"));
                let items = self.items.get(&to).ok_or(())?;
                let mut query = Element::builder("query", DISCO_ITEMS_NS);
                for item in items {
                    query = query.append(
                        Element::builder("item", DISCO_ITEMS_NS)
                            .attr(
                                minidom::rxml::xml_ncname!("jid").to_owned(),
                                item.jid.as_str(),
                            )
                            .attr(
                                minidom::rxml::xml_ncname!("node").to_owned(),
                                item.node.as_deref(),
                            )
                            .build(),
                    );
                }
                return Ok(Element::builder("iq", CLIENT_NS)
                    .append(query.build())
                    .build());
            }
            self.queried.borrow_mut().push((to.clone(), "info"));
            let info = self.infos.get(&to).ok_or(())?;
            let mut query = Element::builder("query", DISCO_INFO_NS);
            for identity in &info.identities {
                query = query.append(
                    Element::builder("identity", DISCO_INFO_NS)
                        .attr(
                            minidom::rxml::xml_ncname!("category").to_owned(),
                            identity.category.as_str(),
                        )
                        .attr(
                            minidom::rxml::xml_ncname!("type").to_owned(),
                            identity.identity_type.as_str(),
                        )
                        .build(),
                );
            }
            for feature in &info.features {
                query = query.append(
                    Element::builder("feature", DISCO_INFO_NS)
                        .attr(
                            minidom::rxml::xml_ncname!("var").to_owned(),
                            feature.as_str(),
                        )
                        .build(),
                );
            }
            Ok(Element::builder("iq", CLIENT_NS)
                .attr(minidom::rxml::xml_ncname!("from").to_owned(), to.as_str())
                .append(query.build())
                .build())
        }
    }

    fn block_on<F: std::future::Future>(future: F) -> F::Output {
        futures::executor::block_on(future)
    }

    #[test]
    fn account_walk_resolves_from_the_account_domain() {
        let disco = FakeDisco::deployment("rawkode.chat");
        let services = block_on(discover_component_services_with("rawkode.chat", |iq| {
            let reply = disco.answer(iq);
            async move { reply }
        }))
        .expect("resolves");
        assert_eq!(services.push, Some(bare("push.rawkode.chat")));
        assert_eq!(services.calls, Some(bare("calls.rawkode.chat")));
        assert!(disco
            .queried
            .borrow()
            .iter()
            .all(|(to, _)| to.ends_with("rawkode.chat")));
    }

    #[test]
    fn account_walk_falls_back_when_the_listing_fails() {
        let disco = FakeDisco::deployment("other.test");
        let services = block_on(discover_component_services_with("rawkode.chat", |iq| {
            let reply = disco.answer(iq);
            async move { reply }
        }))
        .expect("resolves");
        assert_eq!(services.push, Some(bare("push.rawkode.chat")));
        assert_eq!(services.community, Some(bare("community.rawkode.chat")));
    }

    #[test]
    fn account_walk_keeps_the_entire_listing_in_bare_jid_order() {
        let domain = "waddle.test";
        let mut disco = FakeDisco::deployment(domain);
        disco.items.insert(
            domain.to_string(),
            [
                ("spaces.waddle.test", Some("directory")),
                ("files.waddle.test", None), // No disco#info response.
                ("muc.waddle.test/desktop", None),
                ("community.waddle.test", Some("feed")),
                ("muc.waddle.test/mobile", Some("rooms")),
                ("spaces.waddle.test", None),
                ("files.waddle.test", None),
                ("spaces.waddle.test", None),
            ]
            .map(|(jid, node)| DiscoItem {
                jid: jid.to_string(),
                node: node.map(str::to_string),
                name: None,
            })
            .into(),
        );
        let services = block_on(discover_component_services_with(domain, |iq| {
            let reply = disco.answer(iq);
            async move { reply }
        }))
        .expect("resolves");
        assert_eq!(
            services.home_services.components,
            [
                bare("spaces.waddle.test"),
                bare("files.waddle.test"),
                bare("muc.waddle.test"),
                bare("community.waddle.test"),
            ]
        );
        assert_eq!(
            services.home_services.spaces,
            Some(bare("spaces.waddle.test"))
        );
        assert_eq!(services.home_services.muc, None);
        assert_eq!(services.community, None);
    }

    #[test]
    fn account_walk_checks_the_sender_of_discovery_replies() {
        let domain = "waddle.test";
        let disco = FakeDisco::deployment(domain);
        for (target, from) in [
            (domain, Some("other.test")),
            ("muc.waddle.test", Some("other.test")),
            ("muc.waddle.test", None),
        ] {
            let services = block_on(discover_component_services_with(domain, |iq| {
                let change_sender = iq.attr("to") == Some(target);
                let reply = disco.answer(iq).map(|mut reply| {
                    if change_sender {
                        let ns = minidom::rxml::Namespace::NONE;
                        let attr = minidom::rxml::xml_ncname!("from");
                        if let Some(from) = from {
                            reply.set_attr(ns, attr.to_owned(), from);
                        } else {
                            reply.attrs_mut().remove(&ns, attr);
                        }
                    }
                    reply
                });
                async move { reply }
            }))
            .expect("resolves");

            assert_eq!(services.home_services.muc, None);
            if target == domain {
                assert!(services.home_services.components.is_empty());
            } else {
                assert!(services
                    .home_services
                    .components
                    .contains(&bare("muc.waddle.test")));
            }
        }
    }

    #[test]
    fn room_on_another_server_uses_that_servers_mixer() {
        let disco =
            FakeDisco::deployment("rawkode.chat").with(FakeDisco::deployment("waddle.social"));
        let account =
            resolve_component_services("rawkode.chat", Some(&waddle_listing("rawkode.chat")))
                .expect("resolves");
        let room = bare("chat@muc.waddle.social");
        let mixer = block_on(discover_room_call_service_with(&room, &account, |iq| {
            let reply = disco.answer(iq);
            async move { reply }
        }));
        assert_eq!(mixer, Some(bare("calls.waddle.social")));
        assert!(!disco
            .queried
            .borrow()
            .iter()
            .any(|(to, _)| to.ends_with("rawkode.chat")));
    }

    #[test]
    fn room_on_the_home_service_uses_the_account_mixer_without_queries() {
        let disco = FakeDisco::deployment("rawkode.chat");
        let account =
            resolve_component_services("rawkode.chat", Some(&waddle_listing("rawkode.chat")))
                .expect("resolves");
        let mixer = block_on(discover_room_call_service_with(
            &bare("general@muc.rawkode.chat"),
            &account,
            |iq| {
                let reply = disco.answer(iq);
                async move { reply }
            },
        ));
        assert_eq!(mixer, Some(bare("calls.rawkode.chat")));
        assert!(disco.queried.borrow().is_empty());
    }

    #[test]
    fn room_whose_host_cannot_be_confirmed_has_no_mixer() {
        let account =
            resolve_component_services("rawkode.chat", Some(&waddle_listing("rawkode.chat")))
                .expect("resolves");
        // The parent domain answers but does not list the room's service.
        let disco = FakeDisco::deployment("waddle.social");
        let mixer = block_on(discover_room_call_service_with(
            &bare("chat@rooms.elsewhere.waddle.social"),
            &account,
            |iq| {
                let reply = disco.answer(iq);
                async move { reply }
            },
        ));
        assert_eq!(mixer, None);
        // An unreachable host has no mixer either.
        let unreachable = FakeDisco::deployment("rawkode.chat");
        let mixer = block_on(discover_room_call_service_with(
            &bare("chat@muc.waddle.social"),
            &account,
            |iq| {
                let reply = unreachable.answer(iq);
                async move { reply }
            },
        ));
        assert_eq!(mixer, None);
    }

    #[test]
    fn room_host_without_a_mixer_has_no_call_service() {
        let account =
            resolve_component_services("rawkode.chat", Some(&waddle_listing("rawkode.chat")))
                .expect("resolves");
        let mut disco = FakeDisco::deployment("waddle.social");
        disco.items.insert(
            "waddle.social".to_string(),
            vec![DiscoItem {
                jid: "muc.waddle.social".to_string(),
                node: None,
                name: None,
            }],
        );
        let mixer = block_on(discover_room_call_service_with(
            &bare("chat@muc.waddle.social"),
            &account,
            |iq| {
                let reply = disco.answer(iq);
                async move { reply }
            },
        ));
        assert_eq!(mixer, None);
    }
}

// XEP-0068 form-type discrimination — these tests pin the disco#info
// parser's refusal to honor a smuggled FORM_TYPE in a non-disco form.
// Push command wire-shape coverage lives alongside the typed builders
// in `xep/xep0050.rs`, `xep/xep0357.rs`, and the integration test at
// `tests/register_push_device_against_fake_service.rs`.

#[test]
fn parse_disco_data_form_ignores_form_type_in_submit_form() {
    // XEP-0068 §4.3: a FORM_TYPE field is only a context indicator
    // when (a) the field itself carries `type='hidden'` AND (b) the
    // wrapping `<x/>` is `type='form'` or `type='result'`. A
    // `<x type='submit'>` form is a user-supplied payload, NOT a
    // disco-style advertisement — accepting its FORM_TYPE would let a
    // malicious server smuggle an attacker-claimed context indicator
    // past downstream callers that key off `form.form_type`.
    let iq = Element::builder("iq", CLIENT_NS)
        .attr(minidom::rxml::xml_ncname!("type").to_owned(), "result")
        .append(
            Element::builder("query", DISCO_INFO_NS)
                .append(
                    // The hostile shape: `<x type='submit'>` with a
                    // well-formed hidden FORM_TYPE field. The parser
                    // MUST drop form_type to None even though the
                    // field itself is hidden.
                    Element::builder("x", DATA_FORMS_NS)
                        .attr(minidom::rxml::xml_ncname!("type").to_owned(), "submit")
                        .append(
                            Element::builder("field", DATA_FORMS_NS)
                                .attr(minidom::rxml::xml_ncname!("var").to_owned(), "FORM_TYPE")
                                .attr(minidom::rxml::xml_ncname!("type").to_owned(), "hidden")
                                .append(
                                    Element::builder("value", DATA_FORMS_NS)
                                        .append("urn:waddle:push:vapid:0")
                                        .build(),
                                )
                                .build(),
                        )
                        .append(
                            Element::builder("field", DATA_FORMS_NS)
                                .attr(minidom::rxml::xml_ncname!("var").to_owned(), "public-key")
                                .append(
                                    Element::builder("value", DATA_FORMS_NS)
                                        .append("BNcRdreALRFXTkOOUHK1")
                                        .build(),
                                )
                                .build(),
                        )
                        .build(),
                )
                .build(),
        )
        .build();
    let result = parse_disco_info_result(&iq, "push.example.com").expect("parses");
    assert_eq!(
        result.forms.len(),
        1,
        "submit form is still surfaced — only its form_type is ignored"
    );
    assert_eq!(
        result.forms[0].form_type, None,
        "FORM_TYPE in a `submit` form MUST NOT act as a context indicator"
    );
    // Fields themselves are preserved verbatim so a downstream caller
    // that knows the form is a submit payload (e.g. publish-options)
    // can still consume them.
    assert!(result.forms[0].fields.iter().any(|f| f.var == "FORM_TYPE"
        && f.values.first().map(|v| v.as_str()) == Some("urn:waddle:push:vapid:0")));
}

#[test]
fn parse_disco_data_form_ignores_form_type_when_x_type_missing() {
    // `<x/>` without a `type=` attribute is malformed per XEP-0004 §3.1.
    // We refuse to honor any FORM_TYPE inside it.
    let iq = Element::builder("iq", CLIENT_NS)
        .attr(minidom::rxml::xml_ncname!("type").to_owned(), "result")
        .append(
            Element::builder("query", DISCO_INFO_NS)
                .append(
                    Element::builder("x", DATA_FORMS_NS)
                        .append(
                            Element::builder("field", DATA_FORMS_NS)
                                .attr(minidom::rxml::xml_ncname!("var").to_owned(), "FORM_TYPE")
                                .attr(minidom::rxml::xml_ncname!("type").to_owned(), "hidden")
                                .append(
                                    Element::builder("value", DATA_FORMS_NS)
                                        .append("urn:example:something:0")
                                        .build(),
                                )
                                .build(),
                        )
                        .build(),
                )
                .build(),
        )
        .build();
    let result = parse_disco_info_result(&iq, "push.example.com").expect("parses");
    assert_eq!(result.forms[0].form_type, None);
}

// XEP-0357 wire-shape coverage moved to
// `crate::xep::xep0357::tests::enable_iq_with_no_publish_options_carries_no_form_or_provider_fields`
// where it lives alongside the typed builder.

// ── XEP-0402 bookmark merge (discover_topology step 3) ───────────────

mod bookmark_merge {
    use std::cell::RefCell;
    use std::collections::VecDeque;

    use futures::executor::block_on;

    use super::super::bookmarks::{
        bookmark_only_channel, fetch_user_bookmarks, merge_bookmarks_into_channels, stamp_bookmark,
    };
    use super::*;
    use crate::error::{ClientError, ClientResult, StanzaError, StanzaErrorType};
    use crate::push::CommandDriver;
    use crate::xep::xep0402::BookmarkItem;

    struct MockDriver {
        responses: RefCell<VecDeque<ClientResult<Element>>>,
        sent: RefCell<Vec<Element>>,
    }

    impl MockDriver {
        fn new(responses: Vec<ClientResult<Element>>) -> Self {
            Self {
                responses: RefCell::new(responses.into()),
                sent: RefCell::new(Vec::new()),
            }
        }
    }

    impl CommandDriver for MockDriver {
        async fn send_iq(&self, iq: Element) -> ClientResult<Element> {
            self.sent.borrow_mut().push(iq);
            self.responses
                .borrow_mut()
                .pop_front()
                .expect("mock response queued")
        }
    }

    pub(super) fn stanza_error() -> ClientError {
        ClientError::StanzaError(StanzaError {
            error_type: StanzaErrorType::Cancel,
            condition: "item-not-found".to_string(),
            text: None,
            application_condition: None,
        })
    }

    pub(super) fn bookmark(jid: &str, name: Option<&str>, autojoin: bool) -> BookmarkItem {
        BookmarkItem {
            jid: jid.parse().expect("bookmark jid"),
            name: name.map(str::to_string),
            autojoin,
            nick: None,
            password: None,
            extensions: Vec::new(),
        }
    }

    fn catalog_channel(jid: &str) -> DiscoveredChannel {
        let room_jid: BareJid = jid.parse().expect("room jid");
        DiscoveredChannel {
            id: format!("{}::{}", STANDALONE_SPACE_ID, room_jid),
            room_jid,
            name: "Catalog".to_string(),
            description: None,
            channel_type: DiscoveredChannelType::Text,
            position: 0,
            space_id: standalone(),
            autojoin: true,
            user_bookmark: None,
            bookmark_name: None,
            is_group_dm: false,
            members_only: None,
            pin_permission: None,
        }
    }

    fn standalone() -> SpaceNode {
        SpaceNode::try_new(STANDALONE_SPACE_ID).expect("standalone id")
    }

    pub(super) fn bookmarks_response(node: &str, items: Vec<BookmarkItem>) -> Element {
        let mut items_builder = Element::builder("items", PUBSUB_NS)
            .attr(minidom::rxml::xml_ncname!("node").to_owned(), node);
        for item in items {
            items_builder = items_builder.append(
                Element::builder("item", PUBSUB_NS)
                    .attr(
                        minidom::rxml::xml_ncname!("id").to_owned(),
                        item.jid.to_string(),
                    )
                    .append(item.build_conference_element())
                    .build(),
            );
        }
        Element::builder("iq", CLIENT_NS)
            .attr(minidom::rxml::xml_ncname!("type").to_owned(), "result")
            .append(
                Element::builder("pubsub", PUBSUB_NS)
                    .append(items_builder.build())
                    .build(),
            )
            .build()
    }

    pub(super) fn disco_info_response(features: &[&str]) -> Element {
        let mut query = Element::builder("query", DISCO_INFO_NS);
        for feature in features {
            query = query.append(
                Element::builder("feature", DISCO_INFO_NS)
                    .attr(minidom::rxml::xml_ncname!("var").to_owned(), *feature)
                    .build(),
            );
        }
        Element::builder("iq", CLIENT_NS)
            .attr(minidom::rxml::xml_ncname!("type").to_owned(), "result")
            .append(query.build())
            .build()
    }

    fn muc_info() -> DiscoInfoResult {
        DiscoInfoResult {
            jid: "room@muc.waddle.test".to_string(),
            node: None,
            identities: vec![],
            features: vec![MUC_NS.to_string()],
            forms: vec![],
        }
    }

    #[test]
    fn room_name_comes_from_the_conference_identity() {
        let identity = |category: &str, name: Option<&str>| DiscoIdentity {
            category: category.to_string(),
            identity_type: "text".to_string(),
            name: name.map(str::to_string),
        };
        let named = DiscoInfoResult {
            identities: vec![
                identity("automation", Some("Commands")),
                identity("conference", Some("Renamed")),
            ],
            ..muc_info()
        };
        assert_eq!(named.room_name(), Some("Renamed"));

        let blank = DiscoInfoResult {
            identities: vec![
                identity("conference", Some("  ")),
                identity("conference", None),
            ],
            ..muc_info()
        };
        assert_eq!(blank.room_name(), None);
    }

    #[test]
    fn absent_bookmarks_node_is_an_empty_list() {
        // The node does not exist until the first publish.
        let driver = MockDriver::new(vec![Err(stanza_error())]);
        assert_eq!(block_on(fetch_user_bookmarks(&driver)), Some(Vec::new()));
    }

    #[test]
    fn fetch_parses_own_pep_bookmark_items() {
        let driver = MockDriver::new(vec![Ok(bookmarks_response(
            BOOKMARKS_NS,
            vec![bookmark("chat@muc.waddle.test", Some("Chat"), true)],
        ))]);
        let items = block_on(fetch_user_bookmarks(&driver)).expect("bookmarks read");
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].jid.to_string(), "chat@muc.waddle.test");
        // The fetch IQ must omit `to=` so the server routes it to the
        // account's own PEP service (XEP-0163 §3.5).
        assert!(driver.sent.borrow()[0].attr("to").is_none());
    }

    #[test]
    fn bookmark_stamps_autojoin_and_name_onto_catalog_channel() {
        let mut channels = vec![catalog_channel("chat@muc.waddle.test")];
        let driver = MockDriver::new(vec![]);
        let appended = block_on(merge_bookmarks_into_channels(
            &driver,
            &mut channels,
            vec![bookmark("chat@muc.waddle.test", Some("Named"), false)],
            &standalone(),
        ));
        assert_eq!(appended, 0);
        // The bookmark's explicit autojoin=false wins over the
        // catalog default of true.
        assert!(!channels[0].autojoin);
        assert_eq!(channels[0].bookmark_name.as_deref(), Some("Named"));
        // No disco#info round-trip for a room the catalog already has.
        assert!(driver.sent.borrow().is_empty());
    }

    #[test]
    fn non_bookmarked_catalog_channel_keeps_autojoin_default() {
        let mut channels = vec![catalog_channel("chat@muc.waddle.test")];
        let driver = MockDriver::new(vec![]);
        block_on(merge_bookmarks_into_channels(
            &driver,
            &mut channels,
            Vec::new(),
            &standalone(),
        ));
        assert!(channels[0].autojoin);
        assert!(channels[0].bookmark_name.is_none());
    }

    #[test]
    fn bookmark_only_room_kept_when_disco_confirms_muc() {
        let mut channels = vec![catalog_channel("chat@muc.waddle.test")];
        let driver = MockDriver::new(vec![Ok(disco_info_response(&[MUC_NS]))]);
        let appended = block_on(merge_bookmarks_into_channels(
            &driver,
            &mut channels,
            vec![bookmark("secret@muc.waddle.test", Some("Secret"), true)],
            &standalone(),
        ));
        assert_eq!(appended, 1);
        assert_eq!(channels.len(), 2);
        let added = &channels[1];
        assert_eq!(added.room_jid.to_string(), "secret@muc.waddle.test");
        assert_eq!(added.name, "Secret");
        assert_eq!(added.bookmark_name.as_deref(), Some("Secret"));
        assert!(added.autojoin);
        assert!(!added.is_group_dm);
        assert_eq!(added.space_id.as_str(), STANDALONE_SPACE_ID);
        assert_eq!(added.channel_type, DiscoveredChannelType::Text);
    }

    #[test]
    fn bookmark_only_room_dropped_without_muc_feature() {
        // A stale bookmark for a destroyed or non-MUC entity must not
        // surface a phantom channel.
        let mut channels = Vec::new();
        let driver = MockDriver::new(vec![Ok(disco_info_response(&["urn:xmpp:mam:2"]))]);
        let appended = block_on(merge_bookmarks_into_channels(
            &driver,
            &mut channels,
            vec![bookmark("gone@muc.waddle.test", None, true)],
            &standalone(),
        ));
        assert_eq!(appended, 0);
        assert!(channels.is_empty());
    }

    #[test]
    fn bookmark_only_room_dropped_when_disco_info_fails() {
        let mut channels = Vec::new();
        let driver = MockDriver::new(vec![Err(stanza_error())]);
        let appended = block_on(merge_bookmarks_into_channels(
            &driver,
            &mut channels,
            vec![bookmark("gone@muc.waddle.test", None, true)],
            &standalone(),
        ));
        assert_eq!(appended, 0);
        assert!(channels.is_empty());
    }

    #[test]
    fn bookmark_only_group_dm_carries_the_flag() {
        let mut channels = Vec::new();
        let driver = MockDriver::new(vec![Ok(disco_info_response(&[
            MUC_NS,
            WADDLE_GROUP_DM_FEATURE_NS,
        ]))]);
        let appended = block_on(merge_bookmarks_into_channels(
            &driver,
            &mut channels,
            vec![bookmark("gdm@muc.waddle.test", Some("Trio"), true)],
            &standalone(),
        ));
        assert_eq!(appended, 1);
        assert!(channels[0].is_group_dm);
        assert!(channels[0].autojoin);
    }

    #[test]
    fn bookmark_only_channel_reads_waddle_channel_type_metadata() {
        let info = DiscoInfoResult {
            forms: vec![DiscoDataForm {
                form_type: Some(WADDLE_ROOM_METADATA_FORM_TYPE.to_string()),
                fields: vec![DiscoDataField {
                    var: "waddle#channel_type".to_string(),
                    values: vec!["forum".to_string()],
                }],
            }],
            ..muc_info()
        };
        let channel = bookmark_only_channel(
            &bookmark("forum@muc.waddle.test", None, false),
            &info,
            &standalone(),
            3,
        )
        .expect("kept");
        assert_eq!(channel.channel_type, DiscoveredChannelType::Forum);
        assert_eq!(channel.position, 3);
        // No bookmark name: fall back to the room localpart.
        assert_eq!(channel.name, "forum");
        assert!(!channel.autojoin);
    }

    #[test]
    fn stamp_bookmark_overwrites_previous_bookmark_state() {
        let mut channel = catalog_channel("chat@muc.waddle.test");
        channel.autojoin = false;
        channel.bookmark_name = Some("Old".to_string());
        stamp_bookmark(&mut channel, &bookmark("chat@muc.waddle.test", None, true));
        assert!(channel.autojoin);
        assert!(channel.bookmark_name.is_none());
    }
}

#[cfg(all(feature = "native", not(target_arch = "wasm32")))]
mod room_discovery {
    use tokio::sync::{broadcast, mpsc, watch};

    use crate::client::ClientHandle;
    use crate::command::XmppCommand;
    use crate::error::{ClientError, ClientResult, StanzaError, StanzaErrorType};
    use crate::state::SessionSnapshot;

    use super::super::types::DiscoveredTopology;
    use super::super::DiscoveryExt;
    use super::bookmark_merge::{bookmark, bookmarks_response, disco_info_response, stanza_error};
    use super::{DiscoveredChannel, Element, SpaceNode, BOOKMARKS_NS, MUC_NS};
    use crate::xep::xep0402::BookmarkItem;
    use crate::xep::xep0492::{merge_notify_into_extensions, NotifyMode, RichPushSummary};

    fn mock_client(
        mut reply: impl FnMut(&Element) -> ClientResult<Element> + Send + 'static,
    ) -> (ClientHandle, tokio::task::JoinHandle<()>) {
        let (commands, mut requests) = mpsc::channel(1);
        let (events, _) = broadcast::channel(1);
        let state = watch::Sender::new(SessionSnapshot::new());
        let handle = ClientHandle::from_parts(commands, events, state);
        let driver = tokio::spawn(async move {
            while let Some(command) = requests.recv().await {
                let XmppCommand::SendIq { stanza, responder } = command else {
                    panic!("expected a discovery IQ");
                };
                responder
                    .send(reply(&stanza))
                    .expect("waiting for response");
            }
        });
        (handle, driver)
    }

    async fn discover_test_space_channels(
        room_info: ClientResult<Element>,
    ) -> Vec<DiscoveredChannel> {
        let space_items = bookmarks_response(
            "general",
            vec![bookmark("chat@muc.example.com", None, false)],
        );
        let mut replies = [Ok(space_items), room_info].into_iter();
        let (handle, driver) = mock_client(move |_| replies.next().expect("mock response queued"));
        let channels = handle
            .discover_space_channels(
                &"spaces.example.com".parse().expect("space service JID"),
                &SpaceNode::try_new("general").expect("space node"),
            )
            .await
            .expect("discovered space channels");
        drop(handle);
        driver.await.expect("mock driver completed");
        channels
    }

    #[tokio::test(flavor = "current_thread")]
    async fn discovers_members_only_space_channel() {
        let channels =
            discover_test_space_channels(Ok(disco_info_response(&["muc_membersonly"]))).await;
        assert_eq!(channels[0].members_only, Some(true));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn discovers_space_channel_without_members_only_feature() {
        let channels = discover_test_space_channels(Ok(disco_info_response(&["muc_hidden"]))).await;
        assert_eq!(channels[0].members_only, Some(false));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn space_channel_privacy_is_unknown_when_disco_info_fails() {
        let channels = discover_test_space_channels(Err(stanza_error())).await;
        assert_eq!(channels[0].members_only, None);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn topology_discovers_privacy_of_muc_catalog_and_bookmark_only_rooms() {
        let (handle, driver) = mock_client(|iq| {
            let response = match iq.attr("to") {
                Some("example.com" | "spaces.example.com") => {
                    "<iq xmlns='jabber:client' type='result'><query xmlns='http://jabber.org/protocol/disco#items'/></iq>"
                }
                Some("muc.example.com") => r#"<iq xmlns='jabber:client' type='result'>
                    <query xmlns='http://jabber.org/protocol/disco#items'>
                        <item jid='listed@muc.example.com'/>
                        <item jid='unknown@muc.example.com'/>
                    </query>
                </iq>"#,
                None => {
                    return Ok(bookmarks_response(
                        BOOKMARKS_NS,
                        vec![bookmark("bookmarked@muc.example.com", None, false)],
                    ));
                }
                Some("listed@muc.example.com" | "bookmarked@muc.example.com") => {
                    return Ok(disco_info_response(&[MUC_NS, "muc_membersonly"]));
                }
                Some("unknown@muc.example.com") => return Err(stanza_error()),
                target => panic!("unexpected discovery target: {target:?}"),
            };
            Ok(response.parse().expect("valid discovery response"))
        });
        let topology = handle
            .discover_topology("example.com")
            .await
            .expect("discovered topology");
        drop(handle);
        driver.await.expect("mock driver completed");
        let rooms: Vec<_> = topology
            .channels
            .iter()
            .map(|room| (room.room_jid.as_str(), room.members_only))
            .collect();
        assert_eq!(
            rooms,
            [
                ("listed@muc.example.com", Some(true)),
                ("unknown@muc.example.com", None),
                ("bookmarked@muc.example.com", Some(true)),
            ]
        );
    }
    /// A room's disco#info whose Waddle room-metadata form (XEP-0128) says
    /// who may pin; `None` leaves the field out.
    fn room_info_with_pin_permission(value: Option<&str>) -> Element {
        use xmpp_parsers::data_forms::{DataForm, DataFormType, Field, FieldType};
        let fields = value
            .map(|value| Field {
                var: Some(crate::xep::xep0045_owner::FIELD_PIN_PERMISSION.to_string()),
                type_: FieldType::TextSingle,
                label: None,
                required: false,
                desc: None,
                options: vec![],
                values: vec![value.to_string()],
                media: vec![],
                validate: None,
            })
            .into_iter()
            .collect();
        // Shaped as the server builds it (`build_room_metadata_form`): a
        // result form whose FORM_TYPE is a hidden field.
        let form = DataForm::new(
            DataFormType::Result_,
            super::super::WADDLE_ROOM_METADATA_FORM_TYPE,
            fields,
        );
        let mut info = disco_info_response(&[MUC_NS]);
        info.get_child_mut("query", "http://jabber.org/protocol/disco#info")
            .expect("disco#info query")
            .append_child(form.into());
        info
    }

    /// #2606: members learn from the room's disco#info whether they may
    /// pin, for catalog rooms and bookmark-only rooms.
    #[tokio::test(flavor = "current_thread")]
    async fn topology_reads_each_rooms_pin_permission() {
        use crate::xep::xep0045_owner::RoomPinPermission;
        let (handle, driver) = mock_client(|iq| {
            let response = match iq.attr("to") {
                Some("example.com" | "spaces.example.com") => {
                    "<iq xmlns='jabber:client' type='result'><query xmlns='http://jabber.org/protocol/disco#items'/></iq>"
                }
                Some("muc.example.com") => r#"<iq xmlns='jabber:client' type='result'>
                    <query xmlns='http://jabber.org/protocol/disco#items'>
                        <item jid='open@muc.example.com'/>
                        <item jid='plain@muc.example.com'/>
                    </query>
                </iq>"#,
                None => {
                    return Ok(bookmarks_response(
                        BOOKMARKS_NS,
                        vec![bookmark("bookmarked@muc.example.com", None, false)],
                    ));
                }
                Some("open@muc.example.com") => {
                    return Ok(room_info_with_pin_permission(Some("anyone")));
                }
                Some("plain@muc.example.com") => {
                    return Ok(room_info_with_pin_permission(None));
                }
                Some("bookmarked@muc.example.com") => {
                    return Ok(room_info_with_pin_permission(Some("admins-only")));
                }
                target => panic!("unexpected discovery target: {target:?}"),
            };
            Ok(response.parse().expect("valid discovery response"))
        });
        let topology = handle
            .discover_topology("example.com")
            .await
            .expect("discovered topology");
        drop(handle);
        driver.await.expect("mock driver completed");
        let rooms: Vec<_> = topology
            .channels
            .iter()
            .map(|room| (room.room_jid.as_str(), room.pin_permission))
            .collect();
        assert_eq!(
            rooms,
            [
                ("open@muc.example.com", Some(RoomPinPermission::Anyone)),
                ("plain@muc.example.com", None),
                (
                    "bookmarked@muc.example.com",
                    Some(RoomPinPermission::AdminsOnly)
                ),
            ]
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn discovers_space_channel_pin_permission() {
        let channels =
            discover_test_space_channels(Ok(room_info_with_pin_permission(Some("anyone")))).await;
        assert_eq!(
            channels[0].pin_permission,
            Some(crate::xep::xep0045_owner::RoomPinPermission::Anyone)
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn an_unknown_pin_permission_is_unknown() {
        let channels =
            discover_test_space_channels(Ok(room_info_with_pin_permission(Some("everyone")))).await;
        assert_eq!(channels[0].pin_permission, None);
    }

    #[test]
    fn room_info_says_who_waits_before_joining_a_call() {
        use crate::xep::xep0045_owner::WaitingRoomLevel;
        for (value, expected) in [
            (Some("everyone"), Some(WaitingRoomLevel::Everyone)),
            (Some("nobody"), None),
            (None, None),
        ] {
            let value = value.map_or_else(String::new, |value| {
                format!(
                    "<field var='{{urn:waddle:roomconfig}}waitingroom' type='text-single'>\
                     <value>{value}</value></field>"
                )
            });
            let info: Element = format!(
                "<iq xmlns='jabber:client' type='result' from='team@muc.example.org' id='i1'>\
                 <query xmlns='http://jabber.org/protocol/disco#info'>\
                 <x xmlns='jabber:x:data' type='result'>\
                 <field var='FORM_TYPE' type='hidden'><value>urn:waddle:room:0</value></field>\
                 {value}</x></query></iq>"
            )
            .parse()
            .expect("room info");
            let info = crate::discovery::parse_disco_info_result(&info, "team@muc.example.org")
                .expect("disco#info");
            assert_eq!(info.waiting_room(), expected);
        }
    }

    #[test]
    fn room_info_says_whether_the_room_is_archived() {
        for (field, expected) in [
            ("<field var='{urn:waddle:roomconfig}archived' type='boolean'><value>1</value></field>", true),
            ("<field var='{urn:waddle:roomconfig}archived' type='boolean'><value>0</value></field>", false),
            ("", false),
        ] {
            let info: Element = format!(
                "<iq xmlns='jabber:client' type='result' from='team@muc.example.org' id='i1'>\
                 <query xmlns='http://jabber.org/protocol/disco#info'>\
                 <x xmlns='jabber:x:data' type='result'>\
                 <field var='FORM_TYPE' type='hidden'><value>urn:waddle:room:0</value></field>\
                 {field}</x></query></iq>"
            )
            .parse()
            .expect("room info");
            let info = crate::discovery::parse_disco_info_result(&info, "team@muc.example.org")
                .expect("disco#info");
            assert_eq!(info.is_archived(), expected);
        }
    }

    /// A deployment with two listed rooms, whose own-bookmarks query is
    /// answered by `bookmarks`.
    async fn discover_with_bookmarks(
        bookmarks: fn() -> ClientResult<Element>,
    ) -> DiscoveredTopology {
        let (handle, driver) = mock_client(move |iq| {
            let response = match iq.attr("to") {
                Some("example.com" | "spaces.example.com") => {
                    "<iq xmlns='jabber:client' type='result'><query xmlns='http://jabber.org/protocol/disco#items'/></iq>"
                }
                Some("muc.example.com") => r#"<iq xmlns='jabber:client' type='result'>
                    <query xmlns='http://jabber.org/protocol/disco#items'>
                        <item jid='left@muc.example.com'/>
                        <item jid='untouched@muc.example.com'/>
                    </query>
                </iq>"#,
                None => return bookmarks(),
                Some(_) => return Ok(disco_info_response(&[MUC_NS])),
            };
            Ok(response.parse().expect("valid discovery response"))
        });
        let topology = handle
            .discover_topology("example.com")
            .await
            .expect("discovered topology");
        drop(handle);
        driver.await.expect("mock driver completed");
        topology
    }

    /// Per room: whether the user has a bookmark, and whether it says they left.
    fn own_bookmarks(topology: &DiscoveredTopology) -> Vec<(&str, Option<bool>)> {
        topology
            .channels
            .iter()
            .map(|room| {
                let left = room.user_bookmark.map(|bookmark| bookmark.has_left());
                (room.room_jid.as_str(), left)
            })
            .collect()
    }

    fn bookmark_with_mode(jid: &str, autojoin: bool, mode: NotifyMode) -> BookmarkItem {
        let extensions = merge_notify_into_extensions(None, mode, RichPushSummary::OptOut);
        BookmarkItem {
            extensions: extensions.children().cloned().collect(),
            ..bookmark(jid, None, autojoin)
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn topology_reports_the_users_own_bookmark_apart_from_the_default() {
        let topology = discover_with_bookmarks(|| {
            Ok(bookmarks_response(
                BOOKMARKS_NS,
                vec![
                    bookmark_with_mode("left@muc.example.com", false, NotifyMode::Never),
                    bookmark_with_mode("elsewhere@muc.example.com", false, NotifyMode::Never),
                ],
            ))
        })
        .await;
        assert!(topology.bookmarks_loaded);
        assert_eq!(
            own_bookmarks(&topology),
            [
                ("left@muc.example.com", Some(true)),
                ("untouched@muc.example.com", None),
                ("elsewhere@muc.example.com", Some(true)),
            ]
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_room_is_left_only_with_autojoin_off_and_notifications_off() {
        // Bookmarks written only to store a notification mode used to
        // have autojoin off; a muted room that is joined has it on.
        let topology = discover_with_bookmarks(|| {
            Ok(bookmarks_response(
                BOOKMARKS_NS,
                vec![
                    bookmark_with_mode("left@muc.example.com", false, NotifyMode::OnMention),
                    bookmark_with_mode("untouched@muc.example.com", true, NotifyMode::Never),
                    bookmark("elsewhere@muc.example.com", None, false),
                ],
            ))
        })
        .await;
        assert_eq!(
            own_bookmarks(&topology),
            [
                ("left@muc.example.com", Some(false)),
                ("untouched@muc.example.com", Some(false)),
                ("elsewhere@muc.example.com", Some(false)),
            ]
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn topology_says_when_the_users_bookmarks_could_not_be_read() {
        // Without this a room the user left would look like one they
        // never bookmarked, and be joined again.
        let topology = discover_with_bookmarks(|| {
            Err(ClientError::StanzaError(StanzaError {
                error_type: StanzaErrorType::Wait,
                condition: "internal-server-error".to_string(),
                text: None,
                application_condition: None,
            }))
        })
        .await;
        assert!(!topology.bookmarks_loaded);
        assert_eq!(
            own_bookmarks(&topology),
            [
                ("left@muc.example.com", None),
                ("untouched@muc.example.com", None),
            ]
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn an_account_that_never_bookmarked_anything_has_readable_bookmarks() {
        // The node does not exist until the first publish.
        let topology = discover_with_bookmarks(|| Err(stanza_error())).await;
        assert!(topology.bookmarks_loaded);
    }
}

#[test]
fn administered_tenants_come_from_the_server_info_form() {
    let info = DiscoInfoResult {
        jid: "rawkode.academy".to_string(),
        node: None,
        identities: vec![],
        features: vec![],
        forms: vec![
            DiscoDataForm {
                form_type: Some(super::WADDLE_SERVER_INFO_FORM_TYPE.to_string()),
                fields: vec![
                    DiscoDataField {
                        var: "waddle#server_affiliation".to_string(),
                        values: vec!["owner".to_string()],
                    },
                    DiscoDataField {
                        var: super::WADDLE_ADMINISTERED_TENANTS_FIELD.to_string(),
                        values: vec!["rawkode.chat".to_string(), "waddle.social".to_string()],
                    },
                ],
            },
            DiscoDataForm {
                form_type: Some(WADDLE_ROOM_METADATA_FORM_TYPE.to_string()),
                fields: vec![DiscoDataField {
                    var: super::WADDLE_ADMINISTERED_TENANTS_FIELD.to_string(),
                    values: vec!["ignored.example".to_string()],
                }],
            },
        ],
    };
    assert_eq!(
        info.administered_tenants(),
        vec!["rawkode.chat".to_string(), "waddle.social".to_string()]
    );
    let none = DiscoInfoResult {
        forms: vec![],
        ..info
    };
    assert!(none.administered_tenants().is_empty());
}

#[test]
fn administered_tenants_parse_from_a_disco_info_answer() {
    let iq: Element = format!(
        "<iq xmlns='jabber:client' type='result' id='d' from='rawkode.academy'>\
         <query xmlns='{DISCO_INFO_NS}'>\
         <x xmlns='{DATA_FORMS_NS}' type='result'>\
         <field var='FORM_TYPE' type='hidden'><value>urn:waddle:server-info:0</value></field>\
         <field var='waddle#administered_tenants' type='list-multi'>\
         <value>rawkode.chat</value></field></x></query></iq>"
    )
    .parse()
    .expect("iq");
    let info = parse_disco_info_result(&iq, "rawkode.academy").expect("disco");
    assert_eq!(
        info.administered_tenants(),
        vec!["rawkode.chat".to_string()]
    );
}

mod space_images {
    use minidom::Element;

    use super::super::parsing::{
        is_first_party_image_url, parse_space_images, space_images_domain,
    };
    use super::super::{CLIENT_NS, PUBSUB_NS};
    use super::SpaceNode;

    fn image_item(id: &str, url: &str, content_type: &str) -> Element {
        Element::builder("item", PUBSUB_NS)
            .attr(minidom::rxml::xml_ncname!("id").to_owned(), id)
            .append(
                Element::builder("metadata", "urn:xmpp:avatar:metadata")
                    .append(
                        Element::builder("info", "urn:xmpp:avatar:metadata")
                            .attr(minidom::rxml::xml_ncname!("bytes").to_owned(), "10")
                            .attr(minidom::rxml::xml_ncname!("id").to_owned(), "abc")
                            .attr(minidom::rxml::xml_ncname!("type").to_owned(), content_type)
                            .attr(minidom::rxml::xml_ncname!("url").to_owned(), url)
                            .build(),
                    )
                    .build(),
            )
            .build()
    }

    fn response(items: Vec<Element>) -> Element {
        let mut builder = Element::builder("items", PUBSUB_NS)
            .attr(minidom::rxml::xml_ncname!("node").to_owned(), "general");
        for item in items {
            builder = builder.append(item);
        }
        Element::builder("iq", CLIENT_NS)
            .append(
                Element::builder("pubsub", PUBSUB_NS)
                    .append(builder.build())
                    .build(),
            )
            .build()
    }

    fn node() -> SpaceNode {
        SpaceNode::try_new("general").expect("space node")
    }

    #[test]
    fn reads_first_party_avatar_and_banner() {
        let iq = response(vec![
            image_item(
                "urn:xmpp:spaces:avatar:metadata:0",
                "https://upload.example.org/a.png",
                "image/png",
            ),
            image_item(
                "urn:xmpp:spaces:banner:metadata:0",
                "https://example.org/b.png",
                "image/jpeg",
            ),
        ]);
        let images = parse_space_images(&iq, &node(), "example.org");
        assert_eq!(
            images.avatar_url.as_deref(),
            Some("https://upload.example.org/a.png")
        );
        assert_eq!(
            images.banner_url.as_deref(),
            Some("https://example.org/b.png")
        );
    }

    #[test]
    fn ignores_other_hosts_insecure_urls_and_non_images() {
        let iq = response(vec![
            image_item(
                "urn:xmpp:spaces:avatar:metadata:0",
                "https://elsewhere.test/a.png",
                "image/png",
            ),
            image_item(
                "urn:xmpp:spaces:banner:metadata:0",
                "http://example.org/b.png",
                "image/png",
            ),
        ]);
        let images = parse_space_images(&iq, &node(), "example.org");
        assert_eq!(images.avatar_url, None);
        assert_eq!(images.banner_url, None);
        let html = response(vec![image_item(
            "urn:xmpp:spaces:avatar:metadata:0",
            "https://example.org/a",
            "text/html",
        )]);
        assert_eq!(
            parse_space_images(&html, &node(), "example.org").avatar_url,
            None
        );
    }

    #[test]
    fn a_spaces_service_vouches_for_its_servers_domain() {
        let domain = |service: &str| space_images_domain(&service.parse().expect("jid"));
        assert_eq!(domain("spaces.example.org"), "example.org");
        assert_eq!(domain("Spaces.Example.ORG"), "example.org");
        assert_eq!(domain("communities.example.org"), "communities.example.org");
    }

    #[test]
    fn first_party_matches_on_a_label_boundary() {
        assert!(!is_first_party_image_url(
            "https://notexample.org/a.png",
            "example.org"
        ));
        assert!(!is_first_party_image_url(
            "https://example.org.evil.test/a",
            "example.org"
        ));
        assert!(!is_first_party_image_url(
            "https://user@example.org/a.png",
            "example.org"
        ));
        assert!(is_first_party_image_url(
            "https://EXAMPLE.org./a.png",
            "example.org"
        ));
        assert!(!is_first_party_image_url("not a url", "example.org"));
    }
}

#[test]
fn a_disco_info_request_id_cannot_be_guessed() {
    let first = build_disco_info_iq("alice@example.com", None);
    let second = build_disco_info_iq("alice@example.com", None);
    let suffix = |iq: &minidom::Element| {
        iq.attr("id")
            .and_then(|id| id.strip_prefix("disco-info-"))
            .and_then(|rest| uuid::Uuid::parse_str(rest).ok())
    };

    assert!(suffix(&first).is_some(), "the id is a random UUID");
    assert_ne!(suffix(&first), suffix(&second));
}
