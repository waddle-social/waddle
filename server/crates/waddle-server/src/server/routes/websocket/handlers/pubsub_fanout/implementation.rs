//! Implementation behind the parent module facade.

use super::BroadcastOutcome;
use super::HashSet;
use super::Message;
use super::Stanza;
use super::WebSocketState;
use super::{build_pubsub_delete_event, build_pubsub_purge_event, build_pubsub_retract_event};
use super::{build_pubsub_event, AccessModel, PubSubEvent, PubSubItem};
use super::{info, warn};
use super::{owner_self_caps_fan_out, roster_caps_fan_out, CapsFanOutCtx};
use super::{BareJid, FullJid, Jid};
use waddle_xmpp_core::pubsub::build_pubsub_configuration_event;

/// Typed bundle of `fan_out_publish` inputs — keeps the public
/// signature compact (one `state` + one struct) while still letting
/// the helper consume each field by reference.
pub struct FanOutRequest<'a> {
    pub owner: &'a BareJid,
    pub node: &'a str,
    pub published_item: &'a PubSubItem,
    pub item_id: &'a str,
    pub publisher: Option<&'a BareJid>,
    /// `true` when this is a XEP-0163 PEP publish (owner is a user
    /// JID); `false` for generic PubSub / Spaces publishes where the
    /// §3 roster + owner-self passes would be a leak.
    pub is_pep: bool,
}

pub struct FanOutRetractRequest<'a> {
    pub owner: &'a BareJid,
    pub node: &'a str,
    pub item_id: &'a str,
}

/// Dispatch a §7.1 event notification to every deliverable subscriber.
///
/// `req.is_pep` distinguishes XEP-0163 PEP self-publishes (where
/// `owner` is a user JID and the §3 roster + owner-self passes apply)
/// from generic PubSub or Spaces publishes (where `owner` is a service
/// component domain and the §3 passes are skipped). Without this
/// guard, a non-PEP publish would leak to the publisher's roster
/// contacts that happen to advertise `<node>+notify` for the
/// (unrelated) generic node — a real authorization bypass.
pub async fn fan_out_publish(state: &WebSocketState, req: FanOutRequest<'_>) {
    fan_out_event(
        state,
        EventFanOutRequest {
            owner: req.owner,
            node: req.node,
            is_pep: req.is_pep,
            notification: Notification::Publish {
                item: req.published_item,
                item_id: req.item_id,
                publisher: req.publisher,
            },
        },
    )
    .await;
}

/// Publish and retract notifications share recipient authorization and routing.
pub(in crate::server::routes::websocket::handlers::pubsub_fanout) enum Notification<'a> {
    Publish {
        item: &'a PubSubItem,
        item_id: &'a str,
        publisher: Option<&'a BareJid>,
    },
    Retract {
        item_id: &'a str,
        notify: bool,
    },
    /// XEP-0060 §8.4: sent while the node and its subscriptions still exist.
    Delete,
    /// XEP-0060 §8.2.4: the node's configuration changed.
    Configure,
    /// XEP-0060 §8.5: a single `<purge/>` per subscriber.
    Purge,
}

pub(in crate::server::routes::websocket::handlers::pubsub_fanout) struct EventFanOutRequest<'a> {
    pub(in crate::server::routes::websocket::handlers::pubsub_fanout) owner: &'a BareJid,
    pub(in crate::server::routes::websocket::handlers::pubsub_fanout) node: &'a str,
    pub(in crate::server::routes::websocket::handlers::pubsub_fanout) is_pep: bool,
    pub(in crate::server::routes::websocket::handlers::pubsub_fanout) notification:
        Notification<'a>,
}

pub(in crate::server::routes::websocket::handlers::pubsub_fanout) async fn fan_out_event(
    state: &WebSocketState,
    req: EventFanOutRequest<'_>,
) {
    let owner = req.owner;
    let node = req.node;
    let is_pep = req.is_pep;
    let storage = &crate::server::routes::websocket::handlers::tenant_stores::pubsub(state, owner);

    // The Space node of an enrolled host-grant scope delivers no event:
    // a captured subscriber list is not an admission, and the scope's
    // authority is its canonical grants, which PubSub does not consult.
    // Whether a node is enrolled is asked once more if it cannot be told,
    // then the event is dropped. The Spaces and extensions services are
    // recognised by the owner alone: a request addressed to a service
    // counts as a PEP request for `is_pep`.
    let space_node = state
        .tenant_of(owner)
        .is_some_and(|tenant| owner.as_str() == tenant.services().spaces);
    if space_node {
        let host_grants = &state.deps.app_state.host_grants;
        let enrolled = match host_grants.space_enrolled_at(owner, node).await {
            Err(_) => host_grants.space_enrolled_at(owner, node).await,
            decided => decided,
        };
        match enrolled {
            Ok(false) => {}
            Ok(true) => {
                info!(
                    node_kind = "enrolled_space",
                    "Fan-out skipped: the node belongs to an enrolled host-grant scope"
                );
                return;
            }
            Err(_) => {
                warn!(
                    node_kind = "space",
                    "Fan-out dropped: whether the node belongs to an enrolled host-grant scope \
                     could not be told"
                );
                return;
            }
        }
    }
    // A room-bound extension node is resolved to its room once; each
    // subscriber is then asked for its right in that room.
    let route_room =
        crate::server::routes::websocket::handlers::iq::extension_route_room(state, owner, node)
            .await;

    let node_record = match storage.get_node(owner, node).await {
        Ok(Some(record)) => record,
        Ok(None) => {
            warn!(
                owner = %owner,
                node,
                "Fan-out skipped: node disappeared before config fetch"
            );
            return;
        }
        Err(error) => {
            warn!(
                owner = %owner,
                node,
                error = %error,
                "Fan-out skipped: node config fetch failed"
            );
            return;
        }
    };

    let node_cfg = node_record.config.clone();

    // Private PEP nodes carve out of roster + CAPS fan-out even though
    // the published payload is broadcast at the pubsub layer. Whitelist
    // `access_model` only gates the items-fetch path; without this
    // check a contact with `+notify` for the node's namespace would
    // still receive headline events (issue #1094: MDS read-state
    // leaked to the whole roster this way). Derived from the node's
    // actual `access_model` — NOT a node-name allowlist — so any
    // whitelist-configured node (XEP-0490 MDS, XEP-0402 bookmarks,
    // story reads, status preference, DND, DM bookmarks, ...) is
    // private by construction: the §3 roster pass runs only for
    // Open/Presence/Roster nodes; Whitelist/Authorize nodes reach the
    // owner's own resources exclusively (§3.4 owner-self pass).
    let is_private_pep_node = is_pep
        && matches!(
            node_cfg.access_model,
            AccessModel::Whitelist | AccessModel::Authorize
        );

    let subscribers = match storage.list_deliverable_subscribers(owner, node).await {
        Ok(subs) => subs,
        Err(error) => {
            warn!(
                owner = %owner,
                node,
                error = %error,
                "Fan-out skipped: subscriber list fetch failed"
            );
            return;
        }
    };

    // XEP-0163 §3 fan-out is presence-driven, not subscription-driven —
    // an empty deliverable-subscriber list does NOT terminate fan-out.
    // We still need to iterate the publisher's roster for from/both
    // contacts whose CAPS advertise `<node>+notify`.

    let from = Jid::from(owner.clone());
    let event: Message = match req.notification {
        Notification::Publish {
            item,
            item_id,
            publisher,
        } => {
            // §7.1.5: include publisher only when it differs from the owner.
            // §7.1.3.5: honor deliver_payloads only for published items.
            let event_item = PubSubItem {
                id: Some(item_id.to_string()),
                publisher: publisher.filter(|p| *p != owner).cloned(),
                payload: node_cfg
                    .deliver_payloads
                    .then(|| item.payload.clone())
                    .flatten(),
            };
            let event = PubSubEvent::new(node.to_string(), vec![event_item]);
            build_pubsub_event(&from, &from, &event)
        }
        Notification::Retract { item_id, notify } => {
            if !node_cfg.notify_retract && !notify {
                return;
            }
            build_pubsub_retract_event(&from, &from, node, item_id)
        }
        Notification::Delete => {
            if !node_cfg.notify_delete {
                return;
            }
            build_pubsub_delete_event(&from, &from, node)
        }
        Notification::Configure => {
            // XEP-0503: a Space always notifies its subscribers of a
            // configuration change (`pubsub#notify_config` is true).
            if !space_node {
                return;
            }
            // The form tells the Space's name and description as stored.
            let (title, description) = match crate::admin::spaces::read_space_labels(
                crate::server::routes::websocket::handlers::tenant_stores::spaces_metadata(
                    state, owner,
                )
                .as_ref(),
                owner,
                &crate::space_identity::SpaceNode::from(node),
            )
            .await
            {
                Ok(labels) => labels,
                Err(error) => {
                    warn!(
                        owner = %owner,
                        node,
                        error = %error,
                        "Fan-out skipped: Space name and description fetch failed"
                    );
                    return;
                }
            };
            build_pubsub_configuration_event(
                &from,
                &from,
                node,
                &node_cfg,
                Some(waddle_xmpp_core::pubsub::SpaceLabels {
                    title: &title,
                    description: description.as_deref(),
                }),
            )
        }
        Notification::Purge => {
            // §8.5.2: purge notifications follow the node's item-deletion
            // notification setting.
            if !node_cfg.notify_retract {
                return;
            }
            build_pubsub_purge_event(&from, &from, node)
        }
    };

    let mut intended: u32 = 0;
    let mut delivered: u32 = 0;
    let mut dropped_full: u32 = 0;
    let mut dropped_closed: u32 = 0;
    let mut not_connected: u32 = 0;

    // Track resources reached via the explicit-subscribers loop so the
    // roster + CAPS phase doesn't double-deliver to the same client.
    // The publishing resource is deliberately not excluded: XEP-0163 §4
    // sends notifications to all of the owner's connected resources, so it
    // is notified like any other resource (subject to `+notify`), and this
    // set keeps it from receiving a second copy.
    let mut already_delivered: HashSet<FullJid> = HashSet::new();

    // The subscriptions of a Space node that are deliverable when the
    // event is handed over, read once per publication (below).
    let mut still_deliverable: Option<HashSet<waddle_xmpp::pubsub::SubId>> = None;

    // The accounts of other tenants a Space event may be told to, decided
    // once per publication, when the first such subscriber is met.
    let mut co_hosted_audience: Option<
        Option<crate::server::routes::websocket::s2s_spaces::CoHostedAudience>,
    > = None;

    // XEP-0163 §4: "a PEP service MUST NOT send notifications to a
    // subscriber if the user has blocked the subscriber ... by means of
    // XEP-0016 or XEP-0191", and a subscriber that blocked the owner is
    // owed nothing either. Loaded once; failing closed withholds every
    // non-owner explicit subscriber rather than leak to a blocked one.
    let owner_blocklist = if is_pep {
        match crate::server::routes::websocket::handlers::tenant_stores::db(state, owner)
            .blocking_storage()
            .load_blocklist(owner)
            .await
        {
            Ok(list) => Some(list),
            Err(error) => {
                warn!(
                    owner = %owner,
                    node,
                    error = %error,
                    "Withholding explicit PEP subscribers: owner blocklist unreadable; failing closed"
                );
                None
            }
        }
    } else {
        None
    };

    for sub in subscribers {
        // A Space's subscriber at another server holds no resource here.
        // Its notification leaves over S2S, decided apart (below).
        if space_node && !state.serves(&sub.subscriber.to_bare()) {
            continue;
        }
        // A Space's subscriber at another tenant of this process is a remote
        // principal here: it is told what a subscriber at another server is
        // told, and nothing else, on the evidence its subscription recorded.
        // A Space at no served tenant (one a reload removed) tells no one
        // anything; its subscribers here are served (above).
        let co_hosted_subscriber = if space_node {
            let Some(owner_tenant) = state.tenant_of(owner) else {
                continue;
            };
            state
                .tenant_of(&sub.subscriber.to_bare())
                .is_none_or(|subscriber| subscriber.tenant_id() != owner_tenant.tenant_id())
        } else {
            false
        };
        if co_hosted_subscriber {
            if co_hosted_audience.is_none() {
                co_hosted_audience = Some(
                    crate::server::routes::websocket::s2s_spaces::CoHostedAudience::of(
                        state,
                        owner,
                        &node_record,
                        &event,
                    )
                    .await,
                );
            }
            let admitted = match co_hosted_audience.as_ref().and_then(Option::as_ref) {
                Some(audience) => audience.admits(state, &sub.subscriber.to_bare()).await,
                None => false,
            };
            if !admitted {
                continue;
            }
        }
        // A room-bound extension node delivers to whoever may read the room
        // now: a subscription and its affiliation outlive a ban.
        if crate::server::routes::websocket::handlers::iq::extension_route_account_access(
            state,
            &route_room,
            &sub.subscriber.to_bare(),
            crate::permissions::Permission::View,
        )
        .await
            == crate::server::routes::websocket::handlers::iq::ExtensionRouteAccess::Denied
        {
            continue;
        }
        if is_private_pep_node
            && !private_node_subscriber_allowed(
                state,
                owner,
                node,
                &node_cfg,
                &sub.subscriber.to_bare(),
            )
            .await
        {
            continue;
        }

        // A subscription to a presence/roster-model PEP node outlives the
        // roster standing that admitted it: re-check it per delivery.
        if is_pep
            && matches!(
                node_cfg.access_model,
                AccessModel::Presence | AccessModel::Roster
            )
            && sub.subscriber.to_bare() != *owner
        {
            let allowed = matches!(
                crate::pubsub_authz::pep_read_decision(
                    &crate::server::routes::websocket::handlers::tenant_stores::pubsub(
                        state, owner
                    ),
                    &crate::pubsub_authz::ContactDirectory::new(
                        &crate::server::routes::websocket::handlers::tenant_stores::db(
                            state, owner
                        )
                    ),
                    owner,
                    node,
                    &sub.subscriber.to_bare(),
                )
                .await,
                Ok(crate::pubsub_authz::ReadDecision::Allowed)
            );
            if !allowed {
                continue;
            }
        }

        if is_pep && sub.subscriber.to_bare() != *owner {
            let Some(owner_blocklist) = owner_blocklist.as_ref() else {
                continue;
            };
            if owner_blocklist.contains_jid(&sub.subscriber) {
                continue;
            }
            match crate::server::routes::websocket::handlers::tenant_stores::blocking(
                state,
                &sub.subscriber.to_bare(),
            )
            .load_blocklist(&sub.subscriber.to_bare())
            .await
            {
                Ok(list) if !list.contains_jid(&from) => {}
                Ok(_) => continue,
                Err(error) => {
                    warn!(
                        owner = %owner,
                        node,
                        subscriber = %sub.subscriber,
                        error = %error,
                        "Withholding PEP event: subscriber blocklist unreadable; failing closed"
                    );
                    continue;
                }
            }
        }

        let target_resources: Vec<FullJid> = match sub.subscriber.try_as_full() {
            Ok(full) => vec![full.clone()],
            Err(bare) => {
                // §6.1.6: notify all resources of the bare JID. Live
                // resources go through the connection registry; detached
                // (XEP-0198 resumable) sessions are enumerated explicitly
                // so events still reach them via the per-resource SM
                // stash even when the user has no live socket at publish
                // time.
                let mut all = crate::server::routes::websocket::handlers::account_reads::resources(
                    state, bare,
                )
                .await;
                match state
                    .deps
                    .protocol
                    .sm_session_registry
                    .detached_resources_for_user(bare)
                    .await
                {
                    Ok(detached) => all.extend(detached),
                    Err(error) => warn!(
                        bare = %bare,
                        error = %error,
                        "Failed to enumerate detached resources for bare-JID fan-out"
                    ),
                }
                all
            }
        };

        // A Space node's event goes to whoever may receive it when it is
        // handed over, not to whoever could when the subscribers were
        // listed: the list was captured before the event was built and the
        // resources were enumerated, and a subscription removed or an
        // entity banned since then receives nothing. The node's deliverable
        // subscriptions are read again once per publication, here, before
        // its first hand-over, in one statement; a read that fails
        // withholds the event from every subscriber of the node.
        if space_node {
            if still_deliverable.is_none() {
                still_deliverable = Some(
                    match storage.list_deliverable_subscribers(owner, node).await {
                        Ok(current) => current
                            .into_iter()
                            .map(|subscription| subscription.subid)
                            .collect(),
                        Err(error) => {
                            warn!(
                                node_kind = "space",
                                error = %error,
                                "Fan-out withheld an event: the captured subscriptions could not \
                                 be read again"
                            );
                            HashSet::new()
                        }
                    },
                );
            }
            if !still_deliverable
                .as_ref()
                .is_some_and(|deliverable| deliverable.contains(&sub.subid))
            {
                continue;
            }
        }

        let target_resources: Vec<FullJid> = match owner_blocklist.as_ref() {
            Some(blocklist) if is_pep && sub.subscriber.to_bare() != *owner => target_resources
                .into_iter()
                .filter(|resource| !blocklist.contains_jid(&Jid::from(resource.clone())))
                .collect(),
            _ => target_resources,
        };

        if target_resources.is_empty() {
            // Bare-JID subscriber fully offline (no live, no resumable),
            // or a full-JID we never see live. Headline messages MUST
            // NOT go to offline storage (RFC 6121 §8.5.2.1.4); the
            // subscriber catches up via `<items/>` on reconnect.
            intended += 1;
            not_connected += 1;
            continue;
        }

        for resource in target_resources {
            intended += 1;
            already_delivered.insert(resource.clone());
            let to = Jid::from(resource.clone());
            let message = if co_hosted_subscriber {
                // As to a subscriber at another server, without the address
                // of the account that published the item.
                crate::server::routes::websocket::s2s_spaces::for_remote_subscriber(&event, &to)
            } else {
                let mut message = event.clone();
                message.to = Some(to);
                message
            };
            let stanza = Stanza::Message(message);

            match state
                .deps
                .protocol
                .connection_registry
                .try_send_to(&resource, stanza.clone())
            {
                BroadcastOutcome::Delivered => delivered += 1,
                BroadcastOutcome::DroppedFull => dropped_full += 1,
                BroadcastOutcome::DroppedClosed => match state
                    .deps
                    .protocol
                    .sm_session_registry
                    .record_stanza_for_detached_bound_resource(
                        &resource,
                        &stanza,
                        chrono::Utc::now(),
                    )
                    .await
                {
                    Ok(true) => delivered += 1,
                    Ok(false) => dropped_closed += 1,
                    Err(error) => {
                        warn!(
                            resource = %resource,
                            error = %error,
                            "Failed to record fan-out stanza for detached resource after closed live send"
                        );
                        dropped_closed += 1;
                    }
                },
                BroadcastOutcome::NotConnected => {
                    match super::deliver_beyond_this_node(state, &resource, &stanza).await {
                        super::BeyondThisNode::Delivered => delivered += 1,
                        super::BeyondThisNode::Dropped => dropped_closed += 1,
                        super::BeyondThisNode::NotConnected => not_connected += 1,
                    }
                }
            }
        }
    }

    // A Space's subscribers at other servers: each is notified only for a
    // subscription it made itself, decided on the evidence that
    // subscription recorded, and only of a room it may be told of. That is
    // decided off this request: the publication is only queued here.
    if space_node {
        crate::server::routes::websocket::s2s_spaces::queue_remote_notification(
            state,
            owner,
            &node_record,
            &event,
        );
    }

    // XEP-0163 §3: presence-driven fan-out. Two passes follow the
    // explicit-subscribers loop:
    //
    // - Roster pass: every roster from/both contact of the publisher,
    //   filtered by per-resource cached CAPS for `<node>+notify`. This
    //   is the §3 mainline. XEP-0191 blocking is honored both directions
    //   (publisher blocking contact, contact blocking publisher).
    //
    // - Self pass: every presence-available resource of the account
    //   owner (XEP-0163 §4: "A service automatically sends notifications
    //   to all of the account owner's connected resources (subject to
    //   notification filtering)"). Same +notify filter. This includes the
    //   publishing resource itself.
    //
    // Resources mid-resolution (presence with `<c/>` arrived but the
    // disco#info round-trip hasn't completed) carry no ver mapping and
    // are skipped here. Replaying the last item to such a resource on
    // resolution-complete is `send_last_published_item` territory — not
    // yet wired through the runtime; tracked for a follow-up PR.
    let notify_filter = format!("{node}+notify");
    let ctx = CapsFanOutCtx {
        from: &from,
        event: &event,
        notify_filter: &notify_filter,
        roster_model: (node_cfg.access_model == AccessModel::Roster).then_some(&node_cfg),
    };
    // Codex P1 review (PR #439): the §3 roster + owner-self passes
    // are XEP-0163 PEP-specific. For non-PEP publishes (generic
    // PubSub on a service component, Spaces) `owner` is a service
    // domain and the publisher's roster bears no authorization
    // relationship to the published node — running the passes there
    // would leak the event to roster contacts that advertise
    // `<node>+notify` for an unrelated node URI.
    let (roster_metrics, self_metrics) = if is_pep {
        let roster = if is_private_pep_node {
            FanOutMetrics::default()
        } else {
            roster_caps_fan_out(state, owner, &ctx, &mut already_delivered).await
        };
        let self_ = owner_self_caps_fan_out(state, owner, &ctx, &mut already_delivered).await;
        (roster, self_)
    } else {
        (FanOutMetrics::default(), FanOutMetrics::default())
    };
    intended += roster_metrics.intended + self_metrics.intended;
    delivered += roster_metrics.delivered + self_metrics.delivered;
    dropped_full += roster_metrics.dropped_full + self_metrics.dropped_full;
    dropped_closed += roster_metrics.dropped_closed + self_metrics.dropped_closed;
    not_connected += roster_metrics.not_connected + self_metrics.not_connected;

    debug_assert_eq!(
        intended,
        delivered + dropped_full + dropped_closed + not_connected,
        "fan-out accounting must cover every dispatch attempt exactly once"
    );

    info!(
        owner = %owner,
        node,
        intended,
        delivered,
        dropped_full,
        dropped_closed,
        not_connected,
        roster_caps_intended = roster_metrics.intended,
        roster_caps_delivered = roster_metrics.delivered,
        self_caps_intended = self_metrics.intended,
        self_caps_delivered = self_metrics.delivered,
        "PubSub event fan-out complete"
    );
}

/// Whether an explicit subscriber of a private (Whitelist/Authorize)
/// PEP node is entitled to event notifications.
///
/// XEP-0060 §4.5 + §8.9: on a Whitelist node the owner whitelists an
/// entity by affiliating it (member/publisher), and that entity's
/// server-approved subscription MUST then be notified (§7.1) — the
/// access model suppresses the implicit XEP-0163 §3 roster fan-out,
/// not deliveries the owner explicitly authorized.
///
/// Delegates to `pubsub_authz::can_subscribe_with_config` — the same
/// decision arm as the subscribe/read gate — so the fan-out
/// entitlement can never diverge from it: the owner-only carve-out of the
/// bookmarks and joined-spaces nodes and the Authorize arm apply here too.
/// This matters because an XEP-0060 §8.8 owner subscriptions-set
/// writes subscription rows WITHOUT a can_subscribe check — a row's
/// existence is not authorization. The node config fetched once at the
/// top of `fan_out_publish` is reused, so the only per-subscriber
/// storage hit is the affiliation lookup. Fails closed on lookup
/// errors — withholding one event beats leaking to a subscriber we
/// cannot vet.
pub(in crate::server::routes::websocket::handlers::pubsub_fanout) async fn private_node_subscriber_allowed(
    state: &WebSocketState,
    owner: &BareJid,
    node: &str,
    node_cfg: &waddle_xmpp::pubsub::NodeConfig,
    subscriber: &BareJid,
) -> bool {
    if subscriber == owner {
        return true;
    }
    match crate::pubsub_authz::effective_affiliation(
        &crate::server::routes::websocket::handlers::tenant_stores::pubsub(state, owner),
        owner,
        node,
        subscriber,
        true,
    )
    .await
    {
        Ok(affiliation) => crate::pubsub_authz::can_subscribe_with_config(
            node_cfg,
            affiliation,
            owner,
            node,
            subscriber,
            true,
        ),
        Err(error) => {
            warn!(
                owner = %owner,
                node,
                subscriber = %subscriber,
                error = %error,
                "Subscriber authorization lookup failed during private-node fan-out; failing closed"
            );
            false
        }
    }
}

/// Service-node retractions use only explicit subscriptions.
pub async fn fan_out_retract(state: &WebSocketState, req: FanOutRetractRequest<'_>) {
    fan_out_retract_with_options(state, req, false, false).await;
}

/// Service-node retractions with the request's `notify` (XEP-0060
/// §7.2.2.1): subscribers are notified when the node's
/// `pubsub#notify_retract` is on or the request asked for it.
pub async fn fan_out_service_retract(
    state: &WebSocketState,
    req: FanOutRetractRequest<'_>,
    notify: bool,
) {
    fan_out_retract_with_options(state, req, false, notify).await;
}

/// PEP retractions also reach roster contacts and the owner's other resources.
pub async fn fan_out_pep_retract(
    state: &WebSocketState,
    req: FanOutRetractRequest<'_>,
    notify: bool,
) {
    fan_out_retract_with_options(state, req, true, notify).await;
}

pub(in crate::server::routes::websocket::handlers::pubsub_fanout) async fn fan_out_retract_with_options(
    state: &WebSocketState,
    req: FanOutRetractRequest<'_>,
    is_pep: bool,
    notify: bool,
) {
    fan_out_event(
        state,
        EventFanOutRequest {
            owner: req.owner,
            node: req.node,
            is_pep,
            notification: Notification::Retract {
                item_id: req.item_id,
                notify,
            },
        },
    )
    .await;
}

/// XEP-0060 §8.4 node-deletion notification to every deliverable subscriber.
/// Call before the node is removed: its configuration, subscriptions and
/// affiliations decide who is notified.
pub async fn fan_out_delete(state: &WebSocketState, owner: &BareJid, node: &str, is_pep: bool) {
    fan_out_event(
        state,
        EventFanOutRequest {
            owner,
            node,
            is_pep,
            notification: Notification::Delete,
        },
    )
    .await;
}

/// XEP-0060 §8.2.4 configuration change notification to every deliverable
/// subscriber of a Space node, sent after the new configuration is stored.
pub async fn fan_out_configuration(state: &WebSocketState, owner: &BareJid, node: &str) {
    fan_out_event(
        state,
        EventFanOutRequest {
            owner,
            node,
            is_pep: false,
            notification: Notification::Configure,
        },
    )
    .await;
}

/// XEP-0060 §8.9.2 / §12.20 notification to the owners of a Space node that
/// `subscriber`'s subscription changed (`pubsub#notify_sub`).
pub async fn fan_out_subscription_change(
    state: &WebSocketState,
    service: &BareJid,
    node: &str,
    subscriber: &Jid,
    subscription: waddle_xmpp::pubsub::SubscriptionState,
    subid: Option<&waddle_xmpp::pubsub::SubId>,
) {
    let storage =
        &crate::server::routes::websocket::handlers::tenant_stores::pubsub(state, service);
    let rows = match storage.list_node_affiliations(service, node).await {
        Ok(rows) => rows,
        Err(error) => {
            warn!(node, error = %error, "Subscription notice skipped: owners unreadable");
            return;
        }
    };
    let from = Jid::from(service.clone());
    for (owner, affiliation) in rows {
        if affiliation != waddle_xmpp::pubsub::Affiliation::Owner || !state.serves(&owner) {
            continue;
        }
        let mut resources =
            crate::server::routes::websocket::handlers::account_reads::resources(state, &owner)
                .await;
        if let Ok(detached) = state
            .deps
            .protocol
            .sm_session_registry
            .detached_resources_for_user(&owner)
            .await
        {
            resources.extend(detached);
        }
        for resource in resources {
            let message = waddle_xmpp_core::pubsub::build_pubsub_subscription_event(
                &from,
                &Jid::from(resource.clone()),
                node,
                subscriber,
                subscription,
                subid,
            );
            let stanza = Stanza::Message(message);
            let registry = &state.deps.protocol.connection_registry;
            if !matches!(
                registry.try_send_to(&resource, stanza.clone()),
                BroadcastOutcome::Delivered
            ) {
                let _ = state
                    .deps
                    .protocol
                    .sm_session_registry
                    .record_stanza_for_detached_bound_resource(
                        &resource,
                        &stanza,
                        chrono::Utc::now(),
                    )
                    .await;
            }
        }
    }
}

/// XEP-0060 §8.5 node-purge notification to every deliverable subscriber.
pub async fn fan_out_purge(state: &WebSocketState, owner: &BareJid, node: &str, is_pep: bool) {
    fan_out_event(
        state,
        EventFanOutRequest {
            owner,
            node,
            is_pep,
            notification: Notification::Purge,
        },
    )
    .await;
}

#[derive(Default)]
pub(in crate::server::routes::websocket::handlers::pubsub_fanout) struct FanOutMetrics {
    pub(in crate::server::routes::websocket::handlers::pubsub_fanout) intended: u32,
    pub(in crate::server::routes::websocket::handlers::pubsub_fanout) delivered: u32,
    pub(in crate::server::routes::websocket::handlers::pubsub_fanout) dropped_full: u32,
    pub(in crate::server::routes::websocket::handlers::pubsub_fanout) dropped_closed: u32,
    pub(in crate::server::routes::websocket::handlers::pubsub_fanout) not_connected: u32,
}
