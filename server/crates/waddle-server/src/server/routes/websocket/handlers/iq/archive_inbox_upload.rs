use super::{
    bad_request_iq_error, build_fin_iq, build_inbox_entry_message, build_inbox_fin_iq,
    build_iq_error_xml_typed, build_mark_read_result, build_metadata_iq, build_query_form_iq,
    build_result_messages, build_upload_error, build_upload_slot_response, chrono, debug,
    effective_content_type, feature_not_implemented_iq_error, forbidden_iq_error,
    get_managed_channel_for_room, host_grant_read_still_admitted, internal_server_error_iq_error,
    iq_to_xml, is_inbox_iq, is_mam_metadata_query, is_mam_query, is_mam_query_form_request,
    is_mark_read_iq, is_muc_room_jid, is_upload_request, item_not_found_iq_error,
    jid_malformed_iq_error, not_authorized_iq_error, parse_inbox_query, parse_mam_query,
    parse_mark_read, parse_upload_request, resolve_muc_room_archive_access, sanitize_filename,
    stanza_to_xml, warn, BareJid, CheckPermission, ConnectionPhase, InboxFinCounts,
    InboxLastMessage, Object, ObjectType, Permission, RoomArchiveAccess, Stanza, Subject,
    UploadError, UploadSlot, WebSocketState, XmppChannelRecord,
};
use crate::db::actor::DbQueryOne;

pub(super) async fn handle_archive_inbox_upload_iq(
    iq: &xmpp_parsers::iq::Iq,
    id: &str,
    payload_ns: &str,
    domain: &str,
    state: &WebSocketState,
    phase: &ConnectionPhase,
) -> Vec<String> {
    // MAM (Message Archive Management) query or XEP-0313 §7 metadata query
    if is_mam_query(iq) || is_mam_metadata_query(iq) {
        let request_iq = &iq;
        let sender_bare = phase.bound_jid().map(|jid| jid.to_bare());

        // A query without 'to' is handled on behalf of the sender's account
        // (RFC 6120 §10.3.3): it queries the user's own archive, as in
        // XEP-0313 §4's first example.
        let target_bare = match request_iq.to() {
            Some(jid) => {
                let target = jid.to_string();
                let room_target = target.split('/').next().unwrap_or(target.as_str());
                let Ok(target_bare) = room_target.parse::<BareJid>() else {
                    return vec![build_iq_error_xml_typed(
                        id,
                        None,
                        None,
                        jid_malformed_iq_error("Malformed JID in IQ addressing."),
                    )];
                };
                target_bare
            }
            None => {
                let Some(own_bare) = sender_bare.clone() else {
                    return vec![build_iq_error_xml_typed(
                        id,
                        None,
                        None,
                        bad_request_iq_error("Malformed IQ payload."),
                    )];
                };
                own_bare
            }
        };

        // Determine whether this is a personal archive query (to=self or no
        // 'to') or a MUC room archive query. Personal queries are allowed only
        // when the bound session identity matches the requested bare JID.

        let is_personal = sender_bare
            .as_ref()
            .is_some_and(|bare| *bare == target_bare);

        if !is_personal && !is_muc_room_jid(state, &target_bare).await {
            // XEP-0313 §Security: a client asking for an archive it may not
            // access gets 'forbidden'. An account of this server has a
            // personal archive that is not the requester's; anything else
            // names no archive this server hosts.
            if target_bare.domain().as_str() == domain {
                return vec![build_iq_error_xml_typed(
                    id,
                    None,
                    None,
                    forbidden_iq_error("Operation not permitted."),
                )];
            }
            return vec![build_iq_error_xml_typed(
                id,
                None,
                None,
                item_not_found_iq_error("Requested item not found."),
            )];
        }

        // Resolve the managed-channel row once. Both the XEP-0313 §5.1
        // archive gate and the group-DM visibility boundary need it;
        // sharing the lookup avoids a duplicate DB round-trip per query.
        let managed_channel = match get_managed_channel_for_room(state, &target_bare).await {
            Ok(channel) => channel,
            Err(error) => {
                warn!(error = %error, target = %target_bare, "Failed to resolve managed channel for MAM query");
                return vec![build_iq_error_xml_typed(
                    id,
                    None,
                    None,
                    internal_server_error_iq_error("Internal server error."),
                )];
            }
        };

        // XEP-0313 §5.1: a MUC archive MUST only serve users who have the
        // right to enter the room at query time. Gate before any archive
        // read, for every room type (#1093).
        if !is_personal {
            match resolve_muc_room_archive_access(
                state,
                &target_bare,
                sender_bare.as_ref(),
                managed_channel.as_ref(),
            )
            .await
            {
                RoomArchiveAccess::Allowed => {}
                RoomArchiveAccess::Denied => {
                    return vec![build_iq_error_xml_typed(
                        id,
                        None,
                        None,
                        forbidden_iq_error("Operation not permitted."),
                    )];
                }
                RoomArchiveAccess::Error => {
                    return vec![build_iq_error_xml_typed(
                        id,
                        None,
                        None,
                        internal_server_error_iq_error("Internal server error."),
                    )];
                }
            }
        }

        if is_mam_query_form_request(request_iq) {
            return vec![iq_to_xml(build_query_form_iq(request_iq))];
        }

        let visibility = group_dm_archive_visibility(
            state,
            &target_bare,
            sender_bare.as_ref(),
            managed_channel.as_ref(),
        )
        .await;
        let visibility_boundary = match visibility {
            GroupDmArchiveVisibility::NotGroupDm | GroupDmArchiveVisibility::Full => None,
            GroupDmArchiveVisibility::Restricted(boundary) => Some(boundary),
            GroupDmArchiveVisibility::Denied => {
                return vec![build_iq_error_xml_typed(
                    id,
                    None,
                    None,
                    forbidden_iq_error("Operation not permitted."),
                )];
            }
            GroupDmArchiveVisibility::Error => {
                return vec![build_iq_error_xml_typed(
                    id,
                    None,
                    None,
                    internal_server_error_iq_error("Internal server error."),
                )];
            }
        };
        if is_mam_metadata_query(request_iq) {
            let bounds = match crate::server::routes::websocket::handlers::tenant_stores::mam(
                state,
                &target_bare,
            )
            .archive_bounds(
                &target_bare,
                if is_personal {
                    waddle_xmpp::mam::MamArchiveKind::Personal
                } else {
                    waddle_xmpp::mam::MamArchiveKind::Room
                },
                visibility_boundary,
            )
            .await
            {
                Ok(bounds) => bounds,
                Err(err) => {
                    warn!(error = %err, target = %target_bare, "MAM metadata query failed");
                    return vec![build_iq_error_xml_typed(
                        id,
                        None,
                        None,
                        internal_server_error_iq_error("Internal server error."),
                    )];
                }
            };
            // The bounds of a managed room's archive are sent only on a
            // decision taken after they were read, like a page of it.
            if !is_personal
                && host_grant_read_still_admitted(state, &target_bare, sender_bare.as_ref()).await
                    == Some(false)
            {
                return vec![build_iq_error_xml_typed(
                    id,
                    None,
                    None,
                    forbidden_iq_error("Operation not permitted."),
                )];
            }
            return vec![iq_to_xml(build_metadata_iq(request_iq, bounds.as_ref()))];
        }

        let (query_id, mut query) = match parse_mam_query(request_iq) {
            Ok(parsed) => parsed,
            Err(err) => {
                warn!(error = %err, target = %target_bare, "Invalid MAM query");
                if matches!(err, waddle_xmpp::CoreError::NotImplemented) {
                    return vec![build_iq_error_xml_typed(
                        id,
                        None,
                        None,
                        feature_not_implemented_iq_error("Requested feature not implemented."),
                    )];
                }
                return vec![build_iq_error_xml_typed(
                    id,
                    None,
                    None,
                    bad_request_iq_error("Malformed IQ payload."),
                )];
            }
        };

        if let Some(boundary) = visibility_boundary {
            query.start = Some(query.start.map_or(boundary, |start| start.max(boundary)));
        }

        let mut result = match crate::server::routes::websocket::handlers::tenant_stores::mam(
            state,
            &target_bare,
        )
        .query_messages(
            &target_bare,
            if is_personal {
                waddle_xmpp::mam::MamArchiveKind::Personal
            } else {
                waddle_xmpp::mam::MamArchiveKind::Room
            },
            &query,
        )
        .await
        {
            Ok(result) => result,
            Err(waddle_xmpp::mam::MamStorageError::NotFound(_)) => {
                return vec![build_iq_error_xml_typed(
                    id,
                    None,
                    None,
                    item_not_found_iq_error("Requested item not found."),
                )];
            }
            Err(err) => {
                warn!(error = %err, target = %target_bare, "MAM query failed");
                return vec![build_iq_error_xml_typed(
                    id,
                    None,
                    None,
                    internal_server_error_iq_error("Internal server error."),
                )];
            }
        };

        if result.count.is_none() {
            result.count =
                crate::server::routes::websocket::handlers::tenant_stores::mam(state, &target_bare)
                    .count_messages(&target_bare)
                    .await
                    .ok();
        }

        // XEP-0313 §5.1: result `<message/>` envelopes are addressed to
        // the requesting client. Prefer the IQ's `from` (the client JID
        // it stamped on the request) and fall back to the bound JID.
        // Both are typed `Jid` already; the prior `to_string()` /
        // `parse_message_jid` round-trip with an "unknown@localhost"
        // fallback was a hot-path data-loss bug for unauthenticated /
        // unbound edge cases. Reject the request here instead — a MAM
        // query without an addressable recipient is ill-formed.
        let Some(recipient_jid) = request_iq
            .from()
            .cloned()
            .or_else(|| phase.bound_jid().cloned().map(jid::Jid::from))
        else {
            return vec![build_iq_error_xml_typed(
                id,
                None,
                None,
                bad_request_iq_error("Malformed IQ payload."),
            )];
        };

        // XEP-0313 §Security "Sender Impersonation": result envelopes
        // MUST come from the queried archive JID — the room bare JID
        // for MUC archives, the user's own bare JID for personal
        // archives (#1250). `target_bare` is exactly that queried
        // archive address for both cases.
        // A page of a room an enrolled host-grant scope manages is admitted
        // by a decision taken after it was read, so a revoke that committed
        // before the page was read keeps it from being sent.
        if !is_personal
            && host_grant_read_still_admitted(state, &target_bare, sender_bare.as_ref()).await
                == Some(false)
        {
            return vec![build_iq_error_xml_typed(
                id,
                None,
                None,
                forbidden_iq_error("Operation not permitted."),
            )];
        }
        result.arrange_for_transmission(&query);
        let archive_jid = jid::Jid::from(target_bare.clone());
        let mut responses: Vec<String> =
            build_result_messages(&query_id, &archive_jid, &recipient_jid, &result.messages)
                .into_iter()
                .map(|message| stanza_to_xml(&Stanza::Message(message)))
                .collect();
        responses.push(iq_to_xml(build_fin_iq(request_iq, &result)));
        return responses;
    }

    if is_inbox_iq(iq) {
        return handle_inbox_query_iq(iq, id, state, phase).await;
    }

    if is_mark_read_iq(iq) {
        return handle_inbox_mark_read_iq(iq, id, state, phase).await;
    }

    // urn:waddle:threads:0 — global threads view (PR #671).
    if crate::threads::handler::is_threads_iq(iq) {
        use crate::threads::handler::{handle_threads_iq, ThreadsIqOutcome};

        let request_iq = &iq;
        let Some(user_jid) = phase.bound_jid().map(|jid| jid.to_bare()) else {
            return vec![build_iq_error_xml_typed(
                id,
                None,
                None,
                not_authorized_iq_error("Authentication required."),
            )];
        };

        let outcome = handle_threads_iq(
            crate::server::routes::websocket::handlers::tenant_stores::threads(state, &user_jid)
                .as_ref(),
            request_iq,
            Some(&user_jid),
        )
        .await;

        return match outcome {
            ThreadsIqOutcome::Result(payload) => {
                let response = xmpp_parsers::iq::Iq::Result {
                    from: request_iq.to().cloned(),
                    to: request_iq.from().cloned(),
                    id: request_iq.id().to_string(),
                    payload: Some(payload),
                };
                vec![iq_to_xml(response)]
            }
            ThreadsIqOutcome::BadRequest(err) => {
                warn!(error = %err, "Invalid urn:waddle:threads:0 query");
                vec![build_iq_error_xml_typed(
                    id,
                    None,
                    None,
                    bad_request_iq_error("Malformed IQ payload."),
                )]
            }
            ThreadsIqOutcome::Forbidden => vec![build_iq_error_xml_typed(
                id,
                None,
                None,
                forbidden_iq_error("Threads query refused for cross-user target."),
            )],
            ThreadsIqOutcome::NotAuthorized => vec![build_iq_error_xml_typed(
                id,
                None,
                None,
                not_authorized_iq_error("Authentication required."),
            )],
            ThreadsIqOutcome::InternalError(error) => {
                warn!(error = %error, jid = %user_jid, "Failed to page threads");
                vec![build_iq_error_xml_typed(
                    id,
                    None,
                    None,
                    internal_server_error_iq_error("Internal server error."),
                )]
            }
        };
    }

    // urn:xmpp:carbons:2 enable/disable is now served by
    // protocol::handlers::carbons::CarbonsHandler via the short-circuit above.

    // XEP-0363: HTTP File Upload slot request
    if payload_ns == "urn:xmpp:http:upload:0" {
        let request_iq = &iq;
        if is_upload_request(request_iq) {
            let Some(sender_jid) = phase.bound_jid() else {
                return vec![build_iq_error_xml_typed(
                    id,
                    None,
                    None,
                    not_authorized_iq_error("Authentication required."),
                )];
            };
            let request = match parse_upload_request(request_iq) {
                Ok(req) => req,
                Err(e) => {
                    return vec![iq_to_xml(build_upload_error(request_iq, &e))];
                }
            };

            // Check file size limits (default 10 MB). The helper also
            // caps operator configuration to the database BIGINT range
            // so accepted XEP-0363 sizes are stored losslessly.
            let max_size = crate::server::routes::uploads::max_upload_size();
            if request.size > max_size {
                return vec![iq_to_xml(build_upload_error(
                    request_iq,
                    &UploadError::FileTooLarge { max_size },
                ))];
            }
            let Some(size_bytes) = crate::server::routes::uploads::upload_size_to_i64(request.size)
            else {
                return vec![iq_to_xml(build_upload_error(
                    request_iq,
                    &UploadError::FileTooLarge {
                        max_size: crate::server::routes::uploads::MAX_DATABASE_UPLOAD_SIZE,
                    },
                ))];
            };

            let safe_filename = sanitize_filename(&request.filename);
            let content_type = effective_content_type(request.content_type.as_deref()).to_string();
            let slot_id = uuid::Uuid::new_v4().to_string();
            let expires_at = (chrono::Utc::now()
                + chrono::Duration::seconds(waddle_xmpp::xep::xep0363::SLOT_VALIDITY_SECS))
            .to_rfc3339();

            // The slot URLs belong to the requesting tenant, and the slot is
            // recorded for the sender's account: both must be that tenant's.
            if sender_jid.domain().as_str() != domain {
                return vec![build_iq_error_xml_typed(
                    id,
                    None,
                    None,
                    not_authorized_iq_error("No upload service for this domain."),
                )];
            }
            // The slot URLs belong to the requesting tenant; a domain no
            // tenant serves gets no slot rather than the default host's URL.
            let Some(tenant) = state
                .deps
                .app_state
                .tenant_resolver
                .tenant_for_account_domain(domain)
                .filter(|tenant| tenant.xmpp_domain.as_str() == domain)
            else {
                return vec![build_iq_error_xml_typed(
                    id,
                    None,
                    None,
                    not_authorized_iq_error("No upload service for this domain."),
                )];
            };
            let base_url = tenant.base_url_str();
            let base_url = base_url.trim_end_matches('/');
            let put_url = waddle_xmpp::xep::xep0363::slot_put_url(base_url, &slot_id);
            let get_url =
                waddle_xmpp::xep::xep0363::slot_get_url(base_url, &slot_id, &safe_filename);

            // The slot is recorded in the requesting tenant's own database,
            // against that tenant's `maxStorageBytes` quota.
            let reservation = crate::server::tenant_quotas::reserve_upload_slot(
                crate::server::routes::websocket::handlers::tenant_stores::db(
                    state,
                    &sender_jid.to_bare(),
                )
                .global_actor(),
                crate::server::tenant_quotas::NewUploadSlot {
                    id: slot_id.clone(),
                    requester_jid: sender_jid.to_bare().to_string(),
                    filename: safe_filename.clone(),
                    size_bytes,
                    content_type: content_type.clone(),
                    expires_at,
                },
                tenant.xmpp_domain.as_str(),
                tenant.quotas.max_storage_bytes,
            )
            .await;
            match reservation {
                Ok(crate::server::tenant_quotas::UploadSlotReservation::Reserved) => {}
                Ok(crate::server::tenant_quotas::UploadSlotReservation::QuotaReached) => {
                    tracing::info!(
                        tenant = %tenant.tenant_id,
                        "Refusing upload slot: the tenant's storage quota is reached"
                    );
                    return vec![iq_to_xml(build_upload_error(
                        request_iq,
                        &UploadError::QuotaReached { retry_at: None },
                    ))];
                }
                Err(e) => {
                    warn!(error = %e, "Failed to create upload slot in database");
                    return vec![iq_to_xml(build_upload_error(
                        request_iq,
                        &UploadError::InternalError,
                    ))];
                }
            }

            debug!(
                slot_id = %slot_id,
                put_url = %put_url,
                get_url = %get_url,
                "Created upload slot via WebSocket"
            );

            let slot = UploadSlot {
                put_url,
                put_headers: Vec::new(),
                get_url,
            };
            let response = build_upload_slot_response(request_iq, &slot);
            return vec![iq_to_xml(response)];
        }
    }
    Vec::new()
}

enum GroupDmArchiveVisibility {
    NotGroupDm,
    Full,
    Restricted(chrono::DateTime<chrono::Utc>),
    Denied,
    Error,
}

async fn group_dm_archive_visibility(
    state: &WebSocketState,
    room_jid: &BareJid,
    sender_bare: Option<&BareJid>,
    channel: Option<&XmppChannelRecord>,
) -> GroupDmArchiveVisibility {
    let Some(sender_bare) = sender_bare else {
        return GroupDmArchiveVisibility::Denied;
    };
    // The managed-channel row was resolved once by the caller and shared
    // with the archive gate; a `None` row means the room is unmanaged and
    // therefore not a group DM.
    let Some(channel) = channel else {
        return GroupDmArchiveVisibility::NotGroupDm;
    };
    if channel.channel_type != waddle_xmpp::admin::CHANNEL_TYPE_GROUP_DM {
        return GroupDmArchiveVisibility::NotGroupDm;
    }
    let channel_id = channel.id.as_str();

    let allowed = match state.deps.app_state.room_permissions(room_jid) {
        Ok(permissions) => permissions
            .check(CheckPermission {
                subject: Subject::user(sender_bare.to_string()),
                permission: Permission::Member,
                object: Object::new(ObjectType::Channel, channel_id),
            })
            .await
            .map(|response| response.allowed),
        Err(error) => Err(error),
    };
    match allowed {
        Ok(true) => {}
        Ok(false) => return GroupDmArchiveVisibility::Denied,
        Err(error) => {
            warn!(
                error = %error,
                room = %room_jid,
                requester = %sender_bare,
                "Failed to authorize group-DM MAM query"
            );
            return GroupDmArchiveVisibility::Error;
        }
    }

    let actor = crate::server::routes::websocket::handlers::tenant_stores::db(state, room_jid)
        .global_actor()
        .clone();
    let row = match actor
        .ask(DbQueryOne {
            sql: "SELECT visible_after FROM group_dm_archive_boundaries WHERE room_jid = ? AND member_jid = ?".to_string(),
            params: vec![room_jid.to_string().into(), sender_bare.to_string().into()],
        })
        .await
    {
        Ok(Some(row)) => row,
        Ok(None) => return GroupDmArchiveVisibility::Full,
        Err(error) => {
            warn!(
                error = %error,
                room = %room_jid,
                requester = %sender_bare,
                "Failed to load group-DM archive boundary"
            );
            return GroupDmArchiveVisibility::Error;
        }
    };
    match row.first() {
        Some(crate::db::Value::Text(value)) => chrono::DateTime::parse_from_rfc3339(value)
            .map(|dt| GroupDmArchiveVisibility::Restricted(dt.with_timezone(&chrono::Utc)))
            .unwrap_or(GroupDmArchiveVisibility::Error),
        Some(value) if value.is_null() => GroupDmArchiveVisibility::Full,
        _ => GroupDmArchiveVisibility::Error,
    }
}

/// Handle the XEP-0430 `<inbox xmlns='urn:xmpp:inbox:1'/>` IQ-get
/// streaming response. Emits one `<message/>` per matched conversation
/// (with an optional embedded MAM `<result>/<forwarded>` body when
/// `messages='true'`) followed by the final `<iq type='result'><fin/></iq>`.
async fn handle_inbox_query_iq(
    iq: &xmpp_parsers::iq::Iq,
    id: &str,
    state: &WebSocketState,
    phase: &ConnectionPhase,
) -> Vec<String> {
    let Some(user_jid) = phase.bound_jid().map(|jid| jid.to_bare()) else {
        return vec![build_iq_error_xml_typed(
            id,
            None,
            None,
            not_authorized_iq_error("Authentication required."),
        )];
    };

    if !matches!(iq, xmpp_parsers::iq::Iq::Get { .. }) {
        return vec![build_iq_error_xml_typed(
            id,
            None,
            None,
            bad_request_iq_error("Malformed IQ payload."),
        )];
    }

    let query = match parse_inbox_query(iq) {
        Ok(query) => query,
        Err(error) => {
            warn!(error = %error, "Invalid XEP-0430 inbox query");
            return vec![build_iq_error_xml_typed(
                id,
                None,
                None,
                bad_request_iq_error("Malformed IQ payload."),
            )];
        }
    };

    let entries =
        match crate::server::routes::websocket::handlers::tenant_stores::inbox(state, &user_jid)
            .list(&user_jid)
            .await
        {
            Ok(entries) => entries,
            Err(error) => {
                warn!(error = %error, jid = %user_jid, "Failed to list inbox");
                return vec![build_iq_error_xml_typed(
                    id,
                    None,
                    None,
                    internal_server_error_iq_error("Internal server error."),
                )];
            }
        };

    // XEP-0430 `<fin/>` counts are inbox-wide ("a total count of
    // conversation entries within the inbox, a count of conversations with
    // unread messages, and a total count of unread messages"), independent
    // of `unread-only` and of the requested RSM page. Aggregate in storage.
    let inbox_counts =
        match crate::server::routes::websocket::handlers::tenant_stores::inbox(state, &user_jid)
            .counts(&user_jid)
            .await
        {
            Ok(counts) => counts,
            Err(error) => {
                warn!(error = %error, jid = %user_jid, "Failed to count inbox");
                return vec![build_iq_error_xml_typed(
                    id,
                    None,
                    None,
                    internal_server_error_iq_error("Internal server error."),
                )];
            }
        };

    // XEP-0430 filtering: drop read conversations when `unread-only`.
    let mut filtered: Vec<_> = entries
        .into_iter()
        .filter(|entry| !query.unread_only || entry.unread > 0)
        .collect();
    filtered.sort_by(|left, right| {
        right
            .last_updated
            .cmp(&left.last_updated)
            .then_with(|| left.partner.cmp(&right.partner))
    });

    // Apply RSM `<max/>` paging. Other RSM cursors (`<after/>`,
    // `<before/>`, `<index/>`) are best-effort: the inbox is
    // small per-user and clients typically request the full set;
    // a future iteration can switch to opaque cursor encoding.
    let (page, rsm_response) = apply_inbox_rsm(filtered, query.rsm.as_ref());

    // Determine the recipient JID for the streamed messages. Use the
    // requesting client's full JID when available; fall back to the
    // bound JID.
    let Some(recipient_jid) = iq
        .from()
        .cloned()
        .or_else(|| phase.bound_jid().cloned().map(jid::Jid::from))
    else {
        return vec![build_iq_error_xml_typed(
            id,
            None,
            None,
            bad_request_iq_error("Malformed IQ payload."),
        )];
    };

    let mut responses: Vec<String> = Vec::with_capacity(page.len() + 1);
    for entry in &page {
        let last_message = if query.messages {
            inbox_last_message_for_entry(state, &user_jid, entry).await
        } else {
            None
        };
        let archive_keepalive;
        let last_message_borrowed: Option<InboxLastMessage<'_>> = match &last_message {
            Some(payload) => {
                archive_keepalive = payload;
                Some(InboxLastMessage {
                    mam_id: archive_keepalive.mam_id.as_str(),
                    forwarded_inner: archive_keepalive.forwarded_inner.clone(),
                    delay_stamp: Some(archive_keepalive.delay_stamp.as_str()),
                })
            }
            None => None,
        };
        let message =
            build_inbox_entry_message(recipient_jid.clone(), iq.id(), entry, last_message_borrowed);
        responses.push(stanza_to_xml(&Stanza::Message(message)));
    }

    let counts = InboxFinCounts {
        total: u32::try_from(inbox_counts.conversations).unwrap_or(u32::MAX),
        unread: u32::try_from(inbox_counts.unread_conversations).unwrap_or(u32::MAX),
        all_unread: u32::try_from(inbox_counts.unread_messages).unwrap_or(u32::MAX),
    };
    let fin = build_inbox_fin_iq(iq, counts, rsm_response);
    responses.push(iq_to_xml(fin));
    responses
}

/// Owned form of the inbox `<result/><forwarded/>` payload kept on
/// the async heap so the typed [`InboxLastMessage`] borrow can be
/// reconstructed when handing it to [`build_inbox_entry_message`].
struct OwnedLastMessage {
    mam_id: String,
    forwarded_inner: xmpp_parsers::minidom::Element,
    delay_stamp: String,
}

/// Resolve the most-recent archived `<message/>` body for one inbox
/// entry by looking it up in MAM keyed on the entry's
/// `last_stanza_id`. Returns `None` when the archive lookup fails or
/// the row is missing — the streamed `<entry/>` still carries the id
/// so clients can decide whether to back-fill via a follow-up MAM
/// query.
async fn inbox_last_message_for_entry(
    state: &WebSocketState,
    user_jid: &BareJid,
    entry: &waddle_xmpp::inbox::InboxEntry,
) -> Option<OwnedLastMessage> {
    // 1:1 conversations archive under the user's bare JID; MUC
    // conversations archive under the room JID. The inbox entry's
    // `partner` field is the right archive key for MUC rows; for
    // direct rows we resolve via the requesting user's archive.
    let archive_jid = match entry.kind {
        waddle_xmpp::inbox::ConversationKind::Direct => user_jid,
        waddle_xmpp::inbox::ConversationKind::MucRoom => &entry.partner,
    };

    let archived =
        match crate::server::routes::websocket::handlers::tenant_stores::mam(state, archive_jid)
            .get_message_by_archive_or_stanza_id(archive_jid, entry.last_stanza_id.as_str())
            .await
        {
            Ok(Some(archived)) => archived,
            Ok(None) => return None,
            Err(error) => {
                warn!(
                    error = %error,
                    archive = %archive_jid,
                    stanza_id = %entry.last_stanza_id,
                    "Inbox: MAM lookup for last message failed"
                );
                return None;
            }
        };

    let inner = waddle_xmpp::mam::archived_inner_message(&archived);
    Some(OwnedLastMessage {
        mam_id: archived.id,
        forwarded_inner: inner,
        delay_stamp: archived.timestamp.to_rfc3339(),
    })
}

/// Apply RSM `<max/>` paging to a sorted inbox list and produce the
/// matching `<set/>` response with `first`/`last`/`count`.
/// Server-side ceiling on one XEP-0430 result page. XEP-0059 §2.1 lets the
/// server return a partial set with an RSM `<set/>` regardless of what the
/// client asked for; an unbounded inbox (one countable `<message/>` per
/// conversation plus `<fin/>`) could otherwise exceed the terminal-recovery
/// window when a send-window pause exhausts mid-response, permanently losing
/// the acknowledged query's tail.
const INBOX_QUERY_MAX_PAGE: usize = 512;

fn apply_inbox_rsm(
    entries: Vec<waddle_xmpp::inbox::InboxEntry>,
    rsm: Option<&waddle_xmpp::xep::xep0059::RsmRequest>,
) -> (
    Vec<waddle_xmpp::inbox::InboxEntry>,
    Option<waddle_xmpp::xep::xep0059::RsmResponse>,
) {
    use waddle_xmpp::xep::xep0059::RsmResponse;

    let total = u32::try_from(entries.len()).unwrap_or(u32::MAX);
    let requested = rsm.and_then(|r| r.max).map(|m| m as usize);
    let effective = requested.map_or(INBOX_QUERY_MAX_PAGE, |max| max.min(INBOX_QUERY_MAX_PAGE));

    // Cursors resolve BEFORE the ceiling. The server-enforced ceiling makes
    // paging mandatory for large inboxes, so a follow-up `<after>` request
    // must actually continue from the advertised cursor — slicing from index
    // zero would repeat page one forever and leave everything past the
    // ceiling unreachable.
    let window_start: usize = match rsm {
        Some(request) => {
            if let Some(after) = request.after.as_deref() {
                entries
                    .iter()
                    .position(|entry| inbox_rsm_cursor(entry) == after)
                    .map_or(entries.len(), |index| index + 1)
            } else if let Some(index) = request.index {
                (index as usize).min(entries.len())
            } else {
                0
            }
        }
        None => 0,
    };
    let window_end: usize = match rsm.and_then(|request| request.before.as_deref()) {
        // XEP-0059 §2.3: an empty <before/> asks for the LAST page.
        Some("") => entries.len(),
        Some(before) => entries
            .iter()
            .position(|entry| inbox_rsm_cursor(entry) == before)
            .unwrap_or(entries.len()),
        None => entries.len(),
    };
    let window_start = window_start.min(window_end);
    let window: Vec<_> = entries
        .into_iter()
        .skip(window_start)
        .take(window_end - window_start)
        .collect();
    let truncated = effective < window.len();
    // XEP-0059 §2.3: ANY `<before/>` request pages BACKWARD — the page is
    // the final `effective` entries immediately preceding the cursor (the
    // empty form being the special case "last page"). Forward truncation
    // applies only to `<after/>`/index/plain requests.
    let backward = rsm.is_some_and(|request| request.before.is_some());
    let (first_index, page): (usize, Vec<_>) = if backward && truncated {
        let skip = window.len().saturating_sub(effective);
        (window_start + skip, window.into_iter().skip(skip).collect())
    } else if truncated {
        (window_start, window.into_iter().take(effective).collect())
    } else {
        (window_start, window)
    };

    // Carry an RSM response whenever the client asked for paging OR the
    // server truncated on its own ceiling — a partial set without `<set/>`
    // would read as complete.
    if rsm.is_none() && !truncated {
        return (page, None);
    }

    let first = page.first().map(inbox_rsm_cursor);
    let last = page.last().map(inbox_rsm_cursor);
    let response = RsmResponse {
        first,
        first_index: Some(u32::try_from(first_index).unwrap_or(u32::MAX)),
        last,
        count: Some(total),
    };
    (page, Some(response))
}

fn inbox_rsm_cursor(entry: &waddle_xmpp::inbox::InboxEntry) -> String {
    // Composite cursor: partner JID + optional thread id, opaque to
    // the client per XEP-0059 §2.1. Encoding stays inside this module
    // so server-side paging can evolve without a wire-shape break.
    match &entry.thread_id {
        Some(thread) => format!("{}#{}", entry.partner, thread),
        None => entry.partner.to_string(),
    }
}

/// Handle the Waddle-private `<mark-read xmlns='urn:waddle:inbox:0'/>`
/// IQ-set. Returns the IQ result and fans the post-update entry out to
/// the user's other resources for cross-device unread-state sync.
async fn handle_inbox_mark_read_iq(
    iq: &xmpp_parsers::iq::Iq,
    id: &str,
    state: &WebSocketState,
    phase: &ConnectionPhase,
) -> Vec<String> {
    let Some(user_jid) = phase.bound_jid().map(|jid| jid.to_bare()) else {
        return vec![build_iq_error_xml_typed(
            id,
            None,
            None,
            not_authorized_iq_error("Authentication required."),
        )];
    };

    let mark_read = match parse_mark_read(iq) {
        Ok(parsed) => parsed,
        Err(error) => {
            warn!(error = %error, "Invalid inbox mark-read");
            return vec![build_iq_error_xml_typed(
                id,
                None,
                None,
                bad_request_iq_error("Malformed IQ payload."),
            )];
        }
    };

    let inbox = crate::server::routes::websocket::handlers::tenant_stores::inbox(state, &user_jid);
    let thread_id = mark_read.thread_id.as_deref();
    // Mark-read reads everything archived so far, so the read position
    // moves to the conversation's latest message: a later XEP-0333 marker
    // or XEP-0490 item for an older message is then stale, and messages
    // read here stay read.
    let updated = match latest_archive_ordinal(state, &user_jid, &mark_read, inbox.as_ref()).await {
        Some(ordinal) => {
            inbox
                .mark_read_at(&user_jid, &mark_read.partner, thread_id, ordinal)
                .await
        }
        None => {
            inbox
                .mark_read(&user_jid, &mark_read.partner, thread_id)
                .await
        }
    };
    let updated = match updated {
        Ok(updated) => updated,
        Err(error) => {
            warn!(error = %error, jid = %user_jid, partner = %mark_read.partner, "Failed to mark inbox read");
            return vec![build_iq_error_xml_typed(
                id,
                None,
                None,
                internal_server_error_iq_error("Internal server error."),
            )];
        }
    };

    if let Some(entry) = updated {
        let deps =
            crate::server::routes::websocket::interpret_loop::build_interpret_deps(state, None);
        crate::server::routes::interpret::push_inbox_update_with(&deps, &user_jid, &entry).await;
    }

    vec![iq_to_xml(build_mark_read_result(iq))]
}

/// Archive position of the latest message of the conversation (or thread) a
/// mark-read names, `None` when the row or the archive cannot say.
async fn latest_archive_ordinal(
    state: &WebSocketState,
    user: &jid::BareJid,
    mark_read: &waddle_xmpp::xep::xep0430::InboxMarkRead,
    inbox: &dyn waddle_xmpp::inbox::storage::InboxStorage,
) -> Option<waddle_xmpp::mam::ArchiveOrdinal> {
    use waddle_xmpp::inbox::ConversationKind;
    use waddle_xmpp::mam::{MamArchiveKind, MamQuery};
    let thread_id = mark_read.thread_id.as_deref();
    let entry = inbox
        .get(user, &mark_read.partner, thread_id)
        .await
        .ok()
        .flatten()?;
    // XEP-0059 §2.3: an empty `before` asks for the last page.
    let mut query = MamQuery {
        max: Some(1),
        before_id: Some(String::new()),
        ..MamQuery::default()
    };
    let (archive, kind) = match entry.kind {
        ConversationKind::MucRoom => {
            query.thread_id = match thread_id {
                Some(thread) => Some(waddle_xmpp_core::mam::ThreadId::try_new(thread)?),
                None => None,
            };
            (&mark_read.partner, MamArchiveKind::Room)
        }
        // A direct thread row is a call thread: it has no archive position
        // of its own.
        ConversationKind::Direct if thread_id.is_some() => return None,
        ConversationKind::Direct => {
            query.with = Some(jid::Jid::from(mark_read.partner.clone()));
            (user, MamArchiveKind::Personal)
        }
    };
    let page = state
        .mam_storage_of(archive)
        .query_messages(archive, kind, &query)
        .await
        .map_err(|error| warn!(%error, jid = %user, "mark-read: latest archive position unknown"))
        .ok()?;
    page.messages.last()?.ordinal
}

#[cfg(test)]
mod inbox_rsm_tests {
    use super::{apply_inbox_rsm, INBOX_QUERY_MAX_PAGE};
    use waddle_xmpp::xep::xep0059::RsmRequest;

    fn entries(count: usize) -> Vec<waddle_xmpp::inbox::InboxEntry> {
        (0..count)
            .map(|index| {
                waddle_xmpp::inbox::InboxEntry::new(
                    format!("peer{index}@example.com")
                        .parse()
                        .expect("valid bare jid"),
                    waddle_xmpp::inbox::ConversationKind::Direct,
                    format!("anchor-{index}"),
                    1_700_000_000_000 + index as i64,
                )
            })
            .collect()
    }

    /// XEP-0430 + XEP-0059 §2.1: the server may return a partial set, but a
    /// partial set MUST carry an RSM `<set/>` so the client can page. The
    /// ceiling keeps one response page well under the terminal-recovery
    /// window so an exhausted send pause cannot strand an acknowledged
    /// query's unbounded tail.
    #[test]
    fn inbox_pages_are_bounded_by_the_server_ceiling() {
        let (page, set) = apply_inbox_rsm(entries(INBOX_QUERY_MAX_PAGE + 100), None);
        assert_eq!(page.len(), INBOX_QUERY_MAX_PAGE);
        let set = set.expect("server-side truncation must advertise RSM paging");
        assert_eq!(
            set.count,
            Some(u32::try_from(INBOX_QUERY_MAX_PAGE + 100).expect("count fits"))
        );

        let (page, set) = apply_inbox_rsm(entries(3), None);
        assert_eq!(page.len(), 3);
        assert!(set.is_none(), "a complete un-paged set stays bare");

        let (page, _) = apply_inbox_rsm(
            entries(20),
            Some(&RsmRequest {
                max: Some(10),
                ..RsmRequest::default()
            }),
        );
        assert_eq!(page.len(), 10);

        let (page, set) = apply_inbox_rsm(
            entries(INBOX_QUERY_MAX_PAGE + 5),
            Some(&RsmRequest {
                max: Some(u32::MAX),
                ..RsmRequest::default()
            }),
        );
        assert_eq!(
            page.len(),
            INBOX_QUERY_MAX_PAGE,
            "a client max above the ceiling is clamped"
        );
        assert!(set.is_some());
    }

    /// The ceiling makes paging mandatory, so the advertised cursor must
    /// actually continue the window: page two starts after page one's last
    /// entry and the response reports the continued first index.
    #[test]
    fn inbox_after_cursor_continues_past_the_ceiling() {
        let all = entries(INBOX_QUERY_MAX_PAGE + 40);
        let (page_one, set_one) = apply_inbox_rsm(all.clone(), None);
        let set_one = set_one.expect("truncated first page advertises paging");
        let after = set_one.last.expect("page one carries a last cursor");

        let (page_two, set_two) = apply_inbox_rsm(
            all,
            Some(&RsmRequest {
                after: Some(after),
                ..RsmRequest::default()
            }),
        );
        assert_eq!(
            page_two.len(),
            40,
            "page two must continue past the ceiling instead of repeating page one"
        );
        assert_ne!(
            page_one.first().map(|entry| entry.partner.clone()),
            page_two.first().map(|entry| entry.partner.clone())
        );
        let set_two = set_two.expect("paged continuation carries a set");
        assert_eq!(
            set_two.first_index,
            Some(u32::try_from(INBOX_QUERY_MAX_PAGE).expect("index fits")),
            "the continuation reports its real window offset"
        );
    }

    /// XEP-0059 §2.3: a nonempty `<before/>` pages BACKWARD — the final
    /// `max` entries immediately preceding the cursor, not the window's
    /// forward prefix.
    #[test]
    fn inbox_before_cursor_returns_the_page_immediately_preceding_it() {
        let all = entries(10);
        let cursor = super::inbox_rsm_cursor(&all[8]);
        let (page, set) = apply_inbox_rsm(
            all,
            Some(&RsmRequest {
                max: Some(2),
                before: Some(cursor),
                ..RsmRequest::default()
            }),
        );
        let partners: Vec<String> = page.iter().map(|entry| entry.partner.to_string()).collect();
        assert_eq!(
            partners,
            vec![
                "peer6@example.com".to_string(),
                "peer7@example.com".to_string()
            ],
            "backward paging returns the entries immediately preceding the cursor"
        );
        assert_eq!(set.expect("set").first_index, Some(6));
    }
}
