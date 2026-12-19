//! PubSub result, error, and notification stanza construction.

use jid::Jid;
use minidom::Element;
use xmpp_parsers::iq::Iq;
use xmpp_parsers::message::{Message, MessageType};

use crate::pubsub::{AccessModel, Affiliation, NodeConfig, SubId, Subscription, SubscriptionState};

use super::{
    PubSubError, PubSubEvent, PubSubItem, NS_PUBSUB, NS_PUBSUB_ERRORS, NS_PUBSUB_EVENT,
    NS_PUBSUB_OWNER,
};
/// Build a PubSub event notification message.
///
/// The message type is `headline` per XEP-0060 §12.18 (default
/// `pubsub#notification_type`) and XEP-0163 §4.3 (PEP MUST be headline).
/// Headline messages are not stored offline (RFC 6121 §8.5.2.1.4), which
/// matches PubSub's catch-up-via-`<items/>` recovery model.
#[must_use]
pub fn build_pubsub_event(from: &Jid, to: &Jid, event: &PubSubEvent) -> Message {
    let mut items_elem = Element::builder("items", NS_PUBSUB_EVENT)
        .attr(minidom::rxml::xml_ncname!("node").to_owned(), &event.node);

    for item in &event.items {
        items_elem = items_elem.append(item.to_element(NS_PUBSUB_EVENT));
    }

    let event_elem = Element::builder("event", NS_PUBSUB_EVENT)
        .append(items_elem.build())
        .build();

    let mut message = Message::new_with_type(MessageType::Headline, Some(to.clone()));
    message.from = Some(from.clone());
    message.payloads.push(event_elem);
    message
}

/// Build a PubSub item retraction event notification.
#[must_use]
pub fn build_pubsub_retract_event(from: &Jid, to: &Jid, node: &str, item_id: &str) -> Message {
    let retract_elem = Element::builder("retract", NS_PUBSUB_EVENT)
        .attr(minidom::rxml::xml_ncname!("id").to_owned(), item_id)
        .build();
    let items_elem = Element::builder("items", NS_PUBSUB_EVENT)
        .attr(minidom::rxml::xml_ncname!("node").to_owned(), node)
        .append(retract_elem)
        .build();
    let event_elem = Element::builder("event", NS_PUBSUB_EVENT)
        .append(items_elem)
        .build();

    let mut message = Message::new_with_type(MessageType::Headline, Some(to.clone()));
    message.from = Some(from.clone());
    message.payloads.push(event_elem);
    message
}

/// Build an XEP-0060 §8.5.2 node purge notification: a single empty `<purge/>`.
#[must_use]
pub fn build_pubsub_purge_event(from: &Jid, to: &Jid, node: &str) -> Message {
    let purge = Element::builder("purge", NS_PUBSUB_EVENT)
        .attr(minidom::rxml::xml_ncname!("node").to_owned(), node)
        .build();
    let event = Element::builder("event", NS_PUBSUB_EVENT)
        .append(purge)
        .build();
    let mut message = Message::new_with_type(MessageType::Headline, Some(to.clone()));
    message.from = Some(from.clone());
    message.payloads.push(event);
    message
}

/// Build an XEP-0060 node deletion notification without a redirect.
#[must_use]
pub fn build_pubsub_delete_event(from: &Jid, to: &Jid, node: &str) -> Message {
    let deleted = Element::builder("delete", NS_PUBSUB_EVENT)
        .attr(minidom::rxml::xml_ncname!("node").to_owned(), node)
        .build();
    let event = Element::builder("event", NS_PUBSUB_EVENT)
        .append(deleted)
        .build();
    let mut message = Message::new_with_type(MessageType::Headline, Some(to.clone()));
    message.from = Some(from.clone());
    message.payloads.push(event);
    message
}

/// Build a PubSub items result IQ.
#[must_use]
pub fn build_pubsub_items_result(original_iq: &Iq, node: &str, items: &[PubSubItem]) -> Iq {
    let mut items_elem = Element::builder("items", NS_PUBSUB)
        .attr(minidom::rxml::xml_ncname!("node").to_owned(), node);

    for item in items {
        items_elem = items_elem.append(item.to_element(NS_PUBSUB));
    }

    let pubsub = Element::builder("pubsub", NS_PUBSUB)
        .append(items_elem.build())
        .build();

    Iq::Result {
        from: original_iq.to().cloned(),
        to: original_iq.from().cloned(),
        id: original_iq.id().to_string(),
        payload: Some(pubsub),
    }
}

/// Build a PubSub publish result IQ.
#[must_use]
pub fn build_pubsub_publish_result(original_iq: &Iq, node: &str, item_id: &str) -> Iq {
    let item_elem = Element::builder("item", NS_PUBSUB)
        .attr(minidom::rxml::xml_ncname!("id").to_owned(), item_id)
        .build();

    let publish_elem = Element::builder("publish", NS_PUBSUB)
        .attr(minidom::rxml::xml_ncname!("node").to_owned(), node)
        .append(item_elem)
        .build();

    let pubsub = Element::builder("pubsub", NS_PUBSUB)
        .append(publish_elem)
        .build();

    Iq::Result {
        from: original_iq.to().cloned(),
        to: original_iq.from().cloned(),
        id: original_iq.id().to_string(),
        payload: Some(pubsub),
    }
}

/// Build a PubSub error IQ response.
#[must_use]
pub fn build_pubsub_error(original_iq: &Iq, error: PubSubError) -> Iq {
    use xmpp_parsers::stanza_error::{DefinedCondition, ErrorType, StanzaError};

    let (error_type, defined_condition) = match error {
        PubSubError::NodeNotFound | PubSubError::ItemNotFound => {
            (ErrorType::Cancel, DefinedCondition::ItemNotFound)
        }
        PubSubError::Forbidden => (ErrorType::Auth, DefinedCondition::Forbidden),
        PubSubError::PresenceSubscriptionRequired | PubSubError::NotInRosterGroup => {
            (ErrorType::Auth, DefinedCondition::NotAuthorized)
        }
        PubSubError::ClosedNode | PubSubError::RoomArchived => {
            (ErrorType::Cancel, DefinedCondition::NotAllowed)
        }
        PubSubError::NodeExists | PubSubError::PreconditionNotMet => {
            (ErrorType::Cancel, DefinedCondition::Conflict)
        }
        PubSubError::BadRequest
        | PubSubError::InvalidJid
        | PubSubError::InvalidSubscriberJid
        | PubSubError::ItemRequired
        | PubSubError::NodeIdRequired
        | PubSubError::InvalidPayload
        | PubSubError::PayloadRequired
        | PubSubError::SubscriptionIdRequired => (ErrorType::Modify, DefinedCondition::BadRequest),
        PubSubError::InvalidSubscriptionId
        | PubSubError::NotAcceptable
        | PubSubError::LastOccurrence
        | PubSubError::VisitorsDisabled
        | PubSubError::TooManyVisitors => (ErrorType::Modify, DefinedCondition::NotAcceptable),
        PubSubError::UnsupportedAccessModel => (ErrorType::Cancel, DefinedCondition::NotAcceptable),
        PubSubError::InstantNodesUnsupported => {
            (ErrorType::Modify, DefinedCondition::NotAcceptable)
        }
        PubSubError::NotSubscribed => (ErrorType::Cancel, DefinedCondition::UnexpectedRequest),
        PubSubError::InternalServerError => {
            (ErrorType::Wait, DefinedCondition::InternalServerError)
        }
        PubSubError::UnsupportedFeature(_) => {
            (ErrorType::Cancel, DefinedCondition::FeatureNotImplemented)
        }
    };

    let mut stanza_error = StanzaError::new(error_type, defined_condition, "en", "");
    if let PubSubError::UnsupportedFeature(feature) = error {
        stanza_error.other = Some(
            Element::builder("unsupported", NS_PUBSUB_ERRORS)
                .attr(
                    minidom::rxml::xml_ncname!("feature").to_owned(),
                    feature.as_str(),
                )
                .build(),
        );
    } else if let PubSubError::PresenceSubscriptionRequired = error {
        stanza_error.other =
            Some(Element::builder("presence-subscription-required", NS_PUBSUB_ERRORS).build());
    } else if let PubSubError::NotInRosterGroup = error {
        stanza_error.other =
            Some(Element::builder("not-in-roster-group", NS_PUBSUB_ERRORS).build());
    } else if let PubSubError::UnsupportedAccessModel = error {
        stanza_error.other =
            Some(Element::builder("unsupported-access-model", NS_PUBSUB_ERRORS).build());
    } else if let PubSubError::ClosedNode = error {
        stanza_error.other = Some(Element::builder("closed-node", NS_PUBSUB_ERRORS).build());
    } else if let PubSubError::RoomArchived = error {
        stanza_error.other = Some(crate::meeting::archived_condition());
    } else if let PubSubError::LastOccurrence = error {
        stanza_error.other = Some(crate::meeting::last_occurrence_condition());
    } else if let PubSubError::VisitorsDisabled = error {
        stanza_error.other = Some(crate::meeting::visitors_disabled_condition());
    } else if let PubSubError::TooManyVisitors = error {
        stanza_error.other = Some(crate::meeting::too_many_visitors_condition());
    } else if let PubSubError::NotSubscribed = error {
        stanza_error.other = Some(Element::builder("not-subscribed", NS_PUBSUB_ERRORS).build());
    } else if let PubSubError::InvalidSubscriptionId = error {
        stanza_error.other = Some(Element::builder("invalid-subid", NS_PUBSUB_ERRORS).build());
    } else if let PubSubError::SubscriptionIdRequired = error {
        stanza_error.other = Some(Element::builder("subid-required", NS_PUBSUB_ERRORS).build());
    } else if let PubSubError::InvalidPayload = error {
        // XEP-0060 §7.1.3.4: attach the pubsub-namespaced
        // <invalid-payload/> condition so clients can distinguish
        // payload-shape rejection from a generic <bad-request/>.
        stanza_error.other = Some(Element::builder("invalid-payload", NS_PUBSUB_ERRORS).build());
    } else if let PubSubError::PreconditionNotMet = error {
        // XEP-0060 §7.1.5: a failed publish-options precondition is a
        // <conflict/> with the pubsub-specific <precondition-not-met/>.
        stanza_error.other =
            Some(Element::builder("precondition-not-met", NS_PUBSUB_ERRORS).build());
    } else if let Some(condition) = match error {
        PubSubError::InvalidSubscriberJid => Some("invalid-jid"),
        PubSubError::ItemRequired => Some("item-required"),
        PubSubError::NodeIdRequired | PubSubError::InstantNodesUnsupported => {
            Some("nodeid-required")
        }
        _ => None,
    } {
        // XEP-0060 §6.1.3.1, §7.1.3.6, §7.2.3, §8.1.2.4, §8.4.3.
        stanza_error.other = Some(Element::builder(condition, NS_PUBSUB_ERRORS).build());
    } else if let PubSubError::PayloadRequired = error {
        // XEP-0060 §7.1.3.3.
        stanza_error.other = Some(Element::builder("payload-required", NS_PUBSUB_ERRORS).build());
    }

    Iq::Error {
        from: original_iq.to().cloned(),
        to: original_iq.from().cloned(),
        id: original_iq.id().to_string(),
        error: stanza_error,
        payload: None,
    }
}

/// Build an empty result IQ for successful requests without a payload.
#[must_use]
pub fn build_pubsub_success(original_iq: &Iq) -> Iq {
    Iq::Result {
        from: original_iq.to().cloned(),
        to: original_iq.from().cloned(),
        id: original_iq.id().to_string(),
        payload: None,
    }
}

/// Build a `<subscribe/>` result IQ that carries `subscription` (XEP-0060 §6.1.6).
#[must_use]
pub fn build_pubsub_subscribe_result(
    original_iq: &Iq,
    node: &str,
    subscriber: &jid::Jid,
    subid: &SubId,
) -> Iq {
    let subscription = Element::builder("subscription", NS_PUBSUB)
        .attr(minidom::rxml::xml_ncname!("node").to_owned(), node)
        .attr(
            minidom::rxml::xml_ncname!("jid").to_owned(),
            subscriber.to_string(),
        )
        .attr(
            minidom::rxml::xml_ncname!("subid").to_owned(),
            subid.to_string(),
        )
        .attr(
            minidom::rxml::xml_ncname!("subscription").to_owned(),
            "subscribed",
        )
        .build();
    let pubsub = Element::builder("pubsub", NS_PUBSUB)
        .append(subscription)
        .build();
    Iq::Result {
        from: original_iq.to().cloned(),
        to: original_iq.from().cloned(),
        id: original_iq.id().to_string(),
        payload: Some(pubsub),
    }
}

/// Build an `<affiliations/>` result IQ for `<affiliations node='...'/>` get.
#[must_use]
pub fn build_pubsub_affiliations_result(
    original_iq: &Iq,
    node: &str,
    rows: &[(jid::BareJid, Affiliation)],
) -> Iq {
    let mut affs = Element::builder("affiliations", NS_PUBSUB_OWNER)
        .attr(minidom::rxml::xml_ncname!("node").to_owned(), node);
    for (entity, aff) in rows {
        affs = affs.append(
            Element::builder("affiliation", NS_PUBSUB_OWNER)
                .attr(
                    minidom::rxml::xml_ncname!("jid").to_owned(),
                    entity.to_string(),
                )
                .attr(
                    minidom::rxml::xml_ncname!("affiliation").to_owned(),
                    aff.to_string(),
                )
                .build(),
        );
    }
    let pubsub = Element::builder("pubsub", NS_PUBSUB_OWNER)
        .append(affs.build())
        .build();
    Iq::Result {
        from: original_iq.to().cloned(),
        to: original_iq.from().cloned(),
        id: original_iq.id().to_string(),
        payload: Some(pubsub),
    }
}

/// Build a `<subscriptions/>` owner result for XEP-0060 §8.8.
#[must_use]
pub fn build_pubsub_owner_subscriptions_result(
    original_iq: &Iq,
    node: &str,
    rows: &[Subscription],
) -> Iq {
    let mut subscriptions = Element::builder("subscriptions", NS_PUBSUB_OWNER)
        .attr(minidom::rxml::xml_ncname!("node").to_owned(), node);
    for row in rows.iter().filter(|row| {
        matches!(
            row.state,
            SubscriptionState::Subscribed | SubscriptionState::Unconfigured
        )
    }) {
        subscriptions = subscriptions.append(
            Element::builder("subscription", NS_PUBSUB_OWNER)
                .attr(
                    minidom::rxml::xml_ncname!("jid").to_owned(),
                    row.subscriber.to_string(),
                )
                .attr(
                    minidom::rxml::xml_ncname!("subscription").to_owned(),
                    row.state.to_string(),
                )
                .attr(
                    minidom::rxml::xml_ncname!("subid").to_owned(),
                    row.subid.to_string(),
                )
                .build(),
        );
    }
    let pubsub = Element::builder("pubsub", NS_PUBSUB_OWNER)
        .append(subscriptions.build())
        .build();
    Iq::Result {
        from: original_iq.to().cloned(),
        to: original_iq.from().cloned(),
        id: original_iq.id().to_string(),
        payload: Some(pubsub),
    }
}

/// Build the result for a `<configure/>` get carrying current node config
/// as a `<x type='form'/>` data form (XEP-0060 §6.4).
#[must_use]
pub fn build_pubsub_configure_form_result(original_iq: &Iq, node: &str, config: &NodeConfig) -> Iq {
    configure_form_result(original_iq, node, config, None)
}

/// The name and description of a Space: the `pubsub#title` and
/// `pubsub#description` of its node configuration (XEP-0060 §16.4.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SpaceLabels<'a> {
    /// The Space's name (`pubsub#title`).
    pub title: &'a str,
    /// The Space's description (`pubsub#description`), if it has one.
    pub description: Option<&'a str>,
}

/// As [`build_pubsub_configure_form_result`] for a Space whose service sends
/// the XEP-0503 `pubsub#notify_sub` and `pubsub#notify_config`
/// notifications: both options are reported as on, and the form carries the
/// Space's `labels`.
#[must_use]
pub fn build_pubsub_space_configure_form_result(
    original_iq: &Iq,
    node: &str,
    config: &NodeConfig,
    labels: SpaceLabels<'_>,
) -> Iq {
    configure_form_result(original_iq, node, config, Some(labels))
}

/// Build the XEP-0060 §8.2.4 configuration change notification: an empty
/// `<configuration/>` for a notification-only node, the configuration as a
/// `result` data form for a node that delivers payloads. `space` is the name
/// and description of a Space, whose form also reports the XEP-0503
/// notification options as on.
#[must_use]
pub fn build_pubsub_configuration_event(
    from: &Jid,
    to: &Jid,
    node: &str,
    config: &NodeConfig,
    space: Option<SpaceLabels<'_>>,
) -> Message {
    let mut configuration = Element::builder("configuration", NS_PUBSUB_EVENT)
        .attr(minidom::rxml::xml_ncname!("node").to_owned(), node);
    if config.deliver_payloads {
        configuration = configuration.append(node_config_form(config, "result", space));
    }
    let event = Element::builder("event", NS_PUBSUB_EVENT)
        .append(configuration.build())
        .build();
    let mut message = Message::new_with_type(MessageType::Headline, Some(to.clone()));
    message.from = Some(from.clone());
    message.payloads.push(event);
    message
}

/// Build the XEP-0060 §8.9.2 / §12.20 subscription state change notification
/// sent to the node owners when `pubsub#notify_sub` is on.
#[must_use]
pub fn build_pubsub_subscription_event(
    from: &Jid,
    to: &Jid,
    node: &str,
    subscriber: &Jid,
    state: SubscriptionState,
    subid: Option<&SubId>,
) -> Message {
    let mut subscription = Element::builder("subscription", NS_PUBSUB_EVENT)
        .attr(minidom::rxml::xml_ncname!("node").to_owned(), node)
        .attr(
            minidom::rxml::xml_ncname!("jid").to_owned(),
            subscriber.to_string(),
        )
        .attr(
            minidom::rxml::xml_ncname!("subscription").to_owned(),
            state.to_string(),
        );
    if let Some(subid) = subid {
        subscription = subscription.attr(
            minidom::rxml::xml_ncname!("subid").to_owned(),
            subid.as_str(),
        );
    }
    let event = Element::builder("event", NS_PUBSUB_EVENT)
        .append(subscription.build())
        .build();
    let mut message = Message::new_with_type(MessageType::Headline, Some(to.clone()));
    message.from = Some(from.clone());
    message.payloads.push(event);
    message
}

fn configure_form_result(
    original_iq: &Iq,
    node: &str,
    config: &NodeConfig,
    space: Option<SpaceLabels<'_>>,
) -> Iq {
    let form = node_config_form(config, "form", space);
    let configure = Element::builder("configure", NS_PUBSUB_OWNER)
        .attr(minidom::rxml::xml_ncname!("node").to_owned(), node)
        .append(form)
        .build();
    let pubsub = Element::builder("pubsub", NS_PUBSUB_OWNER)
        .append(configure)
        .build();
    Iq::Result {
        from: original_iq.to().cloned(),
        to: original_iq.from().cloned(),
        id: original_iq.id().to_string(),
        payload: Some(pubsub),
    }
}

/// The XEP-0060 §16.4.4 node configuration as a data form of `form_type`
/// (`form` or `result`). `space` is given for a Space node only.
fn node_config_form(
    config: &NodeConfig,
    form_type: &str,
    space: Option<SpaceLabels<'_>>,
) -> Element {
    /// A `text-single` field; one without a value when `value` is `None`.
    fn text_field(var: &str, value: Option<&str>) -> Element {
        Element::builder("field", "jabber:x:data")
            .attr(minidom::rxml::xml_ncname!("var").to_owned(), var)
            .attr(minidom::rxml::xml_ncname!("type").to_owned(), "text-single")
            .append_all(value.map(|value| {
                Element::builder("value", "jabber:x:data")
                    .append(value)
                    .build()
            }))
            .build()
    }

    fn field(var: &str, value: &str) -> Element {
        Element::builder("field", "jabber:x:data")
            .attr(minidom::rxml::xml_ncname!("var").to_owned(), var)
            .append(
                Element::builder("value", "jabber:x:data")
                    .append(value)
                    .build(),
            )
            .build()
    }

    /// Build a `type='hidden'` field per XEP-0004 §3.2.
    fn hidden_field(var: &str, value: &str) -> Element {
        Element::builder("field", "jabber:x:data")
            .attr(minidom::rxml::xml_ncname!("var").to_owned(), var)
            .attr(minidom::rxml::xml_ncname!("type").to_owned(), "hidden")
            .append(
                Element::builder("value", "jabber:x:data")
                    .append(value)
                    .build(),
            )
            .build()
    }
    let mut form_builder = Element::builder("x", "jabber:x:data")
        .attr(minidom::rxml::xml_ncname!("type").to_owned(), form_type)
        .append(hidden_field(
            "FORM_TYPE",
            "http://jabber.org/protocol/pubsub#node_config",
        ))
        .append(field(
            "pubsub#access_model",
            &config.access_model.to_string(),
        ))
        .append(field(
            "pubsub#publish_model",
            &config.publish_model.to_string(),
        ));
    if let Some(node_type) = config.node_type {
        form_builder = form_builder.append(field("pubsub#type", node_type.as_str()));
    }
    // XEP-0060 §8.2.4: the service never purges a node when its publisher
    // goes offline, which XEP-0503 requires of every Space.
    form_builder = form_builder.append(
        Element::builder("field", "jabber:x:data")
            .attr(
                minidom::rxml::xml_ncname!("var").to_owned(),
                "pubsub#purge_offline",
            )
            .append(
                Element::builder("value", "jabber:x:data")
                    .append("0")
                    .build(),
            )
            .build(),
    );
    // XEP-0060 §16.4.4 list-multi: one <value/> per allowed roster group.
    // Offered for the `roster` model (or when a list is stored) so the
    // field never appears on nodes it cannot apply to.
    if config.access_model == AccessModel::Roster || !config.roster_groups_allowed.is_empty() {
        let mut groups = Element::builder("field", "jabber:x:data")
            .attr(
                minidom::rxml::xml_ncname!("var").to_owned(),
                "pubsub#roster_groups_allowed",
            )
            .attr(minidom::rxml::xml_ncname!("type").to_owned(), "list-multi");
        for group in &config.roster_groups_allowed {
            groups = groups.append(
                Element::builder("value", "jabber:x:data")
                    .append(group.as_str())
                    .build(),
            );
        }
        form_builder = form_builder.append(groups.build());
    }
    let mut form = form_builder
        // XEP-0060 §16.4.4: `pubsub#max_items` is an integer or `max`; an
        // unbounded node (`u32::MAX`) is rendered as `max`.
        .append(field(
            "pubsub#max_items",
            &max_items_value(config.max_items),
        ))
        // XEP-0060 §16.4.4: seconds, or `max` for no limit.
        .append(field(
            "pubsub#item_expire",
            &config
                .item_expire
                .map_or_else(|| "max".to_owned(), |secs| secs.to_string()),
        ))
        .append(field(
            "pubsub#persist_items",
            if config.persist_items { "1" } else { "0" },
        ))
        .append(field(
            "pubsub#deliver_payloads",
            if config.deliver_payloads { "1" } else { "0" },
        ))
        .append(field(
            "pubsub#notify_retract",
            if config.notify_retract { "1" } else { "0" },
        ))
        .append(field(
            "pubsub#notify_delete",
            if config.notify_delete { "1" } else { "0" },
        ))
        .append(field(
            "pubsub#send_last_published_item",
            &config.send_last_published_item.to_string(),
        ));
    // XEP-0503: a Space service notifies owners of subscription changes and
    // subscribers of configuration changes; its name and description are
    // the `pubsub#title` and `pubsub#description` its owner configures.
    if let Some(labels) = space {
        form = form
            .append(text_field("pubsub#title", Some(labels.title)))
            .append(text_field("pubsub#description", labels.description))
            .append(field("pubsub#notify_sub", "1"))
            .append(field("pubsub#notify_config", "1"));
    }
    form.build()
}

/// XEP-0060 §16.4.4: `pubsub#max_items` is an integer or `max`; an unbounded
/// node (`u32::MAX`) is rendered as `max`.
fn max_items_value(max_items: u32) -> String {
    if max_items == u32::MAX {
        "max".to_owned()
    } else {
        max_items.to_string()
    }
}
