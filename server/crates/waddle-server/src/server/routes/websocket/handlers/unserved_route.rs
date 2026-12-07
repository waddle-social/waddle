//! Messages and presence a bound client addresses to a domain this
//! deployment does not serve (RFC 6120 §10.4).
//!
//! Such a stanza never enters local delivery, the ingress authority or a
//! roster: it is offered to the deployment's remote route, and a stanza the
//! route does not take is answered with a stanza error (RFC 6120 §10.4.3):
//! `remote-server-not-found` while S2S is disabled or the domain cannot
//! name a peer, and the router's own reason otherwise, which for a local
//! account's messages and presence is `service-unavailable` until account
//! traffic across S2S is reviewed (ADR-0020 D7), except a resource's
//! presence and messages for a remote room it joins, occupies or leaves.
//! An error stanza is never answered.
//!
//! With S2S enabled the route also takes a local account's direct messages
//! and presence for remote contacts (ADR-0020 D7, gate G18;
//! `s2s-account-traffic-2047.md`). Before such a stanza is offered, the
//! sender's own XEP-0191 list is checked, as for IQ requests, and a
//! subscription stanza changes the account's half of the subscription only
//! once the route took it. Once accepted, an eligible message is copied to
//! the sender's other Carbons-enabled resources as a `<sent/>` carbon
//! (XEP-0280 §6.1, §7); see `sent_carbon_copy`. A message the route refuses
//! earns its sender an error that is eligible in turn, so the other
//! resources receive the message as a `<sent/>` carbon and the error as a
//! `<received/>` carbon (`copy_refusal`). With S2S off nothing here reads a
//! roster or a blocking list: the route refuses first.
//!
//! The sender's own server keeps the sender's half of a message the route
//! accepted, as it does for a message to a local account: an archivable
//! message is an outgoing message of the sender's XEP-0313 archive and
//! updates the sender's inbox without counting as unread, and the `<sent/>`
//! carbon carries the archive's XEP-0359 `<stanza-id/>`; see
//! `keep_senders_copy`. The routed message never carries that stamp
//! (XEP-0313 §4.1.1).

use jid::{BareJid, FullJid, Jid};
use tracing::debug;
use waddle_xmpp::protocol::handlers::archive::is_archivable;
use waddle_xmpp::protocol::{CarbonKind, IdGenerator, OutboundEvent, UuidV4Generator};
use waddle_xmpp::Stanza;
use waddle_xmpp_core::xep0359::{add_stanza_id, is_stanza_id_element, StanzaId};
use xmpp_parsers::message::Message;

use super::super::interpret_loop::build_interpret_deps;
use super::super::tenancy::TenantContext;
use super::super::transport_xml::stanza_to_xml;
use super::super::WebSocketState;
use crate::destination::{
    offer_stanza, unroutable_reply, RemoteDestination, StanzaOffer, UnroutableReason,
    UnservedDestination, REMOTE_ROUTE_OFFER_TIMEOUT,
};

/// The unserved destination of a client stanza a session of `tenant`
/// addressed to `to`. `tenant` is the connection's own pinned tenant, never
/// looked up again by domain: a tenant a hot reload removed still classifies
/// its own sessions' stanzas against its own domains, never the default
/// tenant's, or `None` when that
/// tenant serves it (or the home domain is unusable, which startup refuses).
///
/// A session is served by its own tenant's domains alone. A domain of
/// another tenant of this process is the remote route's, carried by the S2S
/// router's in-process loopback, unless the in-process path for the other
/// tenant's server domain and services (`co_hosted`) took the stanza first.
///
/// Every message and presence a client sends with a `to` passes here, so a
/// domain spelled exactly as one of the tenant's is recognised as served
/// without preparing it; any other spelling is classified in full.
pub(crate) fn unserved_destination(
    to: Option<&Jid>,
    tenant: &TenantContext,
    state: &WebSocketState,
) -> Option<UnservedDestination> {
    let to = to?;
    if tenant.serves_domain(to.domain()) {
        return None;
    }
    state.classify_destination(tenant, Some(to))?.unserved()
}

/// Route a bound client's message to an unserved domain, and copy it to
/// the sender's other Carbons-enabled resources once the route accepts it.
pub(crate) async fn route_unserved_message(
    mut message: Message,
    destination: UnservedDestination,
    sender: &FullJid,
    state: &WebSocketState,
) -> Vec<String> {
    message.from = Some(Jid::from(sender.clone()));
    let (carbon, senders_copy) = match &destination {
        UnservedDestination::Remote(remote) => (
            sent_carbon_copy(&message, remote),
            Some(routed_copy(&message, remote)),
        ),
        UnservedDestination::Invalid(_) => (None, None),
    };
    if let Some((reply, bounce)) = blocked_reply(
        &Stanza::Message(message.clone()),
        &destination,
        sender,
        state,
    )
    .await
    {
        copy_refusal(carbon, bounce, sender, state).await;
        return reply;
    }
    let offered = offer(Stanza::Message(message), destination, sender, state).await;
    if offered.accepted {
        match senders_copy {
            Some(copy) => keep_senders_copy(copy, carbon, sender, state).await,
            None => {
                if let Some(carbon) = carbon {
                    send_carbons(carbon, CarbonKind::Sent, sender, state).await;
                }
            }
        }
    } else {
        copy_refusal(carbon, offered.reply, sender, state).await;
    }
    offered.replies
}

/// XEP-0280 §6.1: an error "sent in response to a MESSAGE that was eligible
/// for carbons delivery" is itself eligible. A message refused here earned
/// its sender an error, so the sender's other Carbons-enabled resources
/// receive the message as a `<sent/>` carbon and the error as a
/// `<received/>` carbon, and none is left believing it was delivered. The
/// resource that sent the message receives the error itself and is excluded.
/// `sent` is `None` when the message was not eligible, which also withholds
/// the error's copy.
async fn copy_refusal(
    sent: Option<Message>,
    error: Option<Stanza>,
    sender: &FullJid,
    state: &WebSocketState,
) {
    let (Some(sent), Some(Stanza::Message(error))) = (sent, error) else {
        return;
    };
    if error.type_ != xmpp_parsers::message::MessageType::Error {
        return;
    }
    send_carbons(sent, CarbonKind::Sent, sender, state).await;
    send_carbons(error, CarbonKind::Received, sender, state).await;
}

/// The message a `<sent/>` carbon forwards when `message`, addressed to
/// `remote`, is eligible for one, addressed as the route delivers it.
///
/// Eligibility is the server's XEP-0280 §6.1 rule set: a message of type
/// `chat`, a `normal` message with a body, or one with an instant-messaging
/// payload, which covers a private message to a room occupant; never a
/// `groupchat` message or one carrying `<private/>` or a full-JID
/// `<no-copy/>` hint. A message carrying a mediated invitation or a XEP-0249
/// direct invitation is eligible with or without a body.
///
/// The copy goes to every other Carbons-enabled resource of the sender,
/// not only to those sharing the sender's nickname in the room: §6.1 puts
/// that limit in a footnote as a SHOULD and asks clients that are not in
/// the room to ignore such a copy or offer to join first.
fn sent_carbon_copy(message: &Message, remote: &RemoteDestination) -> Option<Message> {
    if !waddle_xmpp::carbons::should_copy_message(message) {
        return None;
    }
    let mut copy = message.clone();
    copy.to = Some(remote.address().clone());
    Some(copy)
}

/// `message` addressed as the route delivers it to `remote`.
fn routed_copy(message: &Message, remote: &RemoteDestination) -> Message {
    let mut copy = message.clone();
    copy.to = Some(remote.address().clone());
    copy
}

/// The sender's half of `copy`, a message the route accepted from `sender`:
/// archived as an outgoing message of the sender's own XEP-0313 archive
/// (XEP-0313: "'incoming' and 'outgoing' messages are viewed within the
/// context of the archived JID") under a fresh XEP-0359 `<stanza-id/>` the
/// sender's archive assigns, projected into the sender's inbox without
/// counting as unread, and copied to the sender's other Carbons-enabled
/// resources as `carbon`, which then carries the same `<stanza-id/>`
/// (XEP-0313 §4.1.1: "servers SHOULD include the element as a child of the
/// forwarded message when using XEP-0280"). The interpreter rewrites the
/// stamp to the id the archive stored. A message that is not archivable
/// keeps only its carbon.
async fn keep_senders_copy(
    mut copy: Message,
    carbon: Option<Message>,
    sender: &FullJid,
    state: &WebSocketState,
) {
    let owner = sender.to_bare();
    let mut events = Vec::new();
    let mut carbon = carbon;
    if let Some(peer) = copy.to.as_ref().map(Jid::to_bare) {
        if is_archivable(&copy) {
            let stanza_id =
                StanzaId::new(UuidV4Generator.fresh_stanza_id(), Jid::from(owner.clone()));
            for message in std::iter::once(&mut copy).chain(carbon.as_mut()) {
                strip_own_stanza_ids(message, &owner);
                add_stanza_id(message, &stanza_id);
            }
            events.push(OutboundEvent::ArchiveDirect {
                archive_jid: owner.clone(),
                from: Jid::from(owner.clone()),
                to: Jid::from(peer.clone()),
                message: Box::new(copy.clone()),
            });
            if waddle_xmpp::inbox::runtime::should_project_message(&copy) {
                events.push(OutboundEvent::ProjectInbox {
                    owner: owner.clone(),
                    peer,
                    message: Box::new(copy),
                    archive_ref: stanza_id,
                    increment_unread: false,
                });
            }
        }
    }
    if let Some(carbon) = carbon {
        events.push(OutboundEvent::SendCarbons {
            owner,
            message: Box::new(carbon),
            kind: CarbonKind::Sent,
            exclude: vec![sender.clone()],
        });
    }
    if events.is_empty() {
        return;
    }
    let deps = build_interpret_deps(state, None);
    let outcome = crate::server::routes::interpret::interpret(events, &deps).await;
    debug_assert!(
        outcome.frames.is_empty(),
        "the sender's half returns no frames"
    );
}

/// Remove every `<stanza-id/>` a client claimed under the sender's own
/// archive or its server's domain (XEP-0359 §5): only the archive's stamp
/// may name them.
fn strip_own_stanza_ids(message: &mut Message, owner: &BareJid) {
    let domain = owner.domain();
    message.payloads.retain(|payload| {
        if !is_stanza_id_element(payload) {
            return true;
        }
        match payload
            .attr("by")
            .map(str::trim)
            .and_then(|raw| raw.parse::<BareJid>().ok())
        {
            Some(by) => &by != owner && by.as_str() != domain.as_str(),
            None => true,
        }
    });
}

/// Copy `carbon`, a message `sender` sent or the error it earned, to the
/// sender's other Carbons-enabled resources, live or detached.
/// The interpreter applies each resource's current Carbons setting.
async fn send_carbons(carbon: Message, kind: CarbonKind, sender: &FullJid, state: &WebSocketState) {
    let deps = build_interpret_deps(state, None);
    let event = OutboundEvent::SendCarbons {
        owner: sender.to_bare(),
        message: Box::new(carbon),
        kind,
        exclude: vec![sender.clone()],
    };
    let outcome = crate::server::routes::interpret::interpret(vec![event], &deps).await;
    debug_assert!(
        outcome.frames.is_empty(),
        "carbon fan-out returns no frames"
    );
}

/// Route a bound client's presence to an unserved domain. A subscription
/// request or response carries the account's bare JID (RFC 6121 §3.1.2),
/// any other presence the bound full JID. Nothing on the roster changes.
pub(crate) async fn route_unserved_presence(
    mut presence: xmpp_parsers::presence::Presence,
    destination: UnservedDestination,
    sender: &FullJid,
    state: &WebSocketState,
) -> Vec<String> {
    use xmpp_parsers::presence::Type;
    presence.from = Some(match presence.type_ {
        Type::Subscribe
        | Type::Subscribed
        | Type::Unsubscribe
        | Type::Unsubscribed
        | Type::Probe => Jid::from(sender.to_bare()),
        _ => Jid::from(sender.clone()),
    });
    // A denial of a remote sender's recorded request is the account's own:
    // the record is forgotten even when the stanza is refused, such as to
    // an address the account blocks or with S2S off (gate G18). With S2S
    // on, the subscription path forgets it as it decides what to route.
    let denial = presence.type_ == Type::Unsubscribed;
    if let Some((reply, _)) = blocked_reply(
        &Stanza::Presence(presence.clone()),
        &destination,
        sender,
        state,
    )
    .await
    {
        if denial {
            forget_denied_request(state, sender, &destination).await;
        }
        return reply;
    }
    let subscription = matches!(
        presence.type_,
        Type::Subscribe | Type::Subscribed | Type::Unsubscribe | Type::Unsubscribed
    );
    if let (true, true, UnservedDestination::Remote(remote)) = (
        subscription,
        crate::server::routes::websocket::s2s_accounts::s2s_enabled(state),
        &destination,
    ) {
        return super::presence::route_remote_subscription(state, sender, presence, remote.clone())
            .await;
    }
    if denial {
        forget_denied_request(state, sender, &destination).await;
    }
    offer(Stanza::Presence(presence), destination, sender, state)
        .await
        .replies
}

/// Forget the subscription request the remote `destination` sent the
/// sender's account, which the sender denies.
async fn forget_denied_request(
    state: &WebSocketState,
    sender: &FullJid,
    destination: &UnservedDestination,
) {
    if let UnservedDestination::Remote(remote) = destination {
        super::presence::forget_request(state, &sender.to_bare(), &remote.address().to_bare())
            .await;
    }
}

/// XEP-0191 §3.3: with S2S enabled, a message or presence to a remote
/// address on the sender's own blocking list is answered with
/// `not-acceptable` and `<blocked/>` and not routed. With S2S off the
/// route's own refusal answers first, as before.
async fn blocked_reply(
    stanza: &Stanza,
    destination: &UnservedDestination,
    sender: &FullJid,
    state: &WebSocketState,
) -> Option<(Vec<String>, Option<Stanza>)> {
    let UnservedDestination::Remote(remote) = destination else {
        return None;
    };
    if !super::presence::sender_blocks(state, sender, remote.address()).await {
        return None;
    }
    debug!("Refusing a stanza to a remote address on the sender's blocking list");
    let reply = super::presence::outgoing_block_reply(stanza, sender);
    Some((reply.iter().map(stanza_to_xml).collect(), reply))
}

/// What became of a stanza offered to the remote route.
struct Offered {
    /// The route took the stanza.
    accepted: bool,
    /// The frames for the sender: the error answering a refused stanza.
    replies: Vec<String>,
    /// That error, as the stanza the sender receives.
    reply: Option<Stanza>,
}

async fn offer(
    stanza: Stanza,
    destination: UnservedDestination,
    sender: &FullJid,
    state: &WebSocketState,
) -> Offered {
    let (accepted, reply) = match destination {
        UnservedDestination::Invalid(reason) => {
            let reason = UnroutableReason::InvalidDestination(reason);
            debug!(?reason, "Refusing a stanza to an unserved domain");
            (
                false,
                unroutable_reply(&stanza, &Jid::from(sender.clone()), sender.domain(), reason),
            )
        }
        UnservedDestination::Remote(remote) => match offer_stanza(
            state.deps.remote_route.as_ref(),
            remote,
            stanza,
            sender.domain(),
            REMOTE_ROUTE_OFFER_TIMEOUT,
        )
        .await
        {
            StanzaOffer::Accepted => (true, None),
            StanzaOffer::Unattributed => (false, None),
            StanzaOffer::Refused { reason, reply } => {
                debug!(?reason, "Refusing a stanza to an unserved domain");
                (false, reply.map(|reply| *reply))
            }
        },
    };
    Offered {
        accepted,
        replies: reply.iter().map(stanza_to_xml).collect(),
        reply,
    }
}
