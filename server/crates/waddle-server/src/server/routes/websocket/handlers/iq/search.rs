use super::{
    bad_request_iq_error, build_iq_error_xml_typed, build_iq_result_xml,
    build_search_form_response, build_search_response_with_rsm, channel_search_iq_error,
    internal_server_error_iq_error, iq_to_xml, is_search_form_request, item_not_found_iq_error,
    parse_search_request, warn, ChannelResult, Element, RsmRequest, RsmResponse,
    SearchRequestError, Searchable, SortKey, WebSocketState, SERVICE_TYPE_MUC,
};
use crate::server::xmpp_channels::list_public_xmpp_channels;

/// Answer a channel search (XEP-0433: "search for public group chats").
/// Only public rooms, the rows the MUC service lists in its public
/// disco#items, are candidates, whoever asks and whether or not they are
/// members. Of those, a room an enrolled host-grant scope manages is found
/// only by an account its canonical grants allow to view it.
pub(super) async fn handle_channel_search_iq(
    iq: &xmpp_parsers::iq::Iq,
    muc_domain: &str,
    state: &WebSocketState,
    requester: Option<&jid::BareJid>,
    response_from: Option<&str>,
    response_to: Option<&str>,
) -> Vec<String> {
    if iq.to().is_some_and(|to| to.to_string() != muc_domain) {
        return vec![build_iq_error_xml_typed(
            iq.id(),
            response_from,
            response_to,
            item_not_found_iq_error("Requested item not found."),
        )];
    }
    if is_search_form_request(iq) {
        return vec![iq_to_xml(build_search_form_response(iq))];
    }
    let request = match parse_search_request(iq) {
        Ok(request) => request,
        Err(error) => {
            return vec![build_iq_error_xml_typed(
                iq.id(),
                response_from,
                response_to,
                channel_search_iq_error(error),
            )];
        }
    };
    // Occupant counts are not tracked for the search, so the user-count
    // order is an unsupported sort key (XEP-0433 "Unsupported Sort Key").
    if request.key != SortKey::Address {
        return vec![build_iq_error_xml_typed(
            iq.id(),
            response_from,
            response_to,
            channel_search_iq_error(SearchRequestError::InvalidSortKey),
        )];
    }
    // XEP-0433: a service must not return service types the searcher has not
    // asked for, and this one holds only XEP-0045 group chats.
    if request
        .types
        .as_ref()
        .is_some_and(|types| !types.iter().any(|t| t == SERVICE_TYPE_MUC))
    {
        let empty = RsmResponse::new().with_count(0);
        return vec![iq_to_xml(build_search_response_with_rsm(iq, &[], &empty))];
    }
    let default_limit = request.max.unwrap_or(50).clamp(1, 200);
    // The service holds the rooms of its own tenant's catalog only.
    let resolver = &state.deps.app_state.tenant_resolver;
    let Some(catalog) = resolver
        .tenant_for_muc_domain(muc_domain)
        .map(|tenant| resolver.tenant_key(&tenant))
    else {
        let empty = RsmResponse::new().with_count(0);
        return vec![iq_to_xml(build_search_response_with_rsm(iq, &[], &empty))];
    };
    let channels = match list_public_xmpp_channels(
        state.deps.app_state.db_pool.global_actor().clone(),
        &catalog,
        500,
        0,
    )
    .await
    {
        Ok(channels) => channels,
        Err(error) => {
            warn!(error = %error, "Failed to load channels for WebSocket search");
            return vec![build_iq_error_xml_typed(
                iq.id(),
                response_from,
                response_to,
                internal_server_error_iq_error("Internal server error."),
            )];
        }
    };
    // The enrolled check is keyed by the room's address on this service, not
    // by the channel identifier another tenant may also use.
    let listed: Vec<_> = channels
        .into_iter()
        .filter(|channel| channel.channel_type != waddle_xmpp::admin::CHANNEL_TYPE_GROUP_DM)
        .filter_map(|channel| {
            let room_jid = waddle_xmpp::managed_room_jid(&channel.id, muc_domain).ok()?;
            Some((channel, room_jid))
        })
        .collect();
    let room_refs: Vec<&jid::BareJid> = listed.iter().map(|(_, room_jid)| room_jid).collect();
    let Ok(enrolled) = state
        .deps
        .app_state
        .host_grants
        .enrolled_rooms(&room_refs)
        .await
    else {
        return vec![build_iq_error_xml_typed(
            iq.id(),
            response_from,
            response_to,
            internal_server_error_iq_error("Internal server error."),
        )];
    };
    let mut results = Vec::new();
    for (channel, room_jid) in listed {
        let managed = enrolled.contains(room_jid.as_str());
        let result = ChannelResult::new(room_jid.to_string())
            .with_name(channel.name)
            .with_description(channel.description.unwrap_or_default());
        if !result.matches_query(&request.query, request.scope) {
            continue;
        }
        if managed && !managed_room_viewable(state, &room_jid, requester).await {
            continue;
        }
        results.push(result);
    }
    // The only sort key offered is the address, which also keeps RSM paging
    // free of duplicates and omissions.
    results.sort_by(|a, b| a.address.cmp(&b.address));
    let (page, rsm) = search_result_page(&results, request.rsm.as_ref(), default_limit);
    vec![iq_to_xml(build_search_response_with_rsm(iq, &page, &rsm))]
}

/// Whether `requester` may view the room at `room_jid`, which an enrolled
/// host-grant scope manages: its canonical grants allow `view`. The grants
/// are read by the room's address, the key the enrolled check used. A room
/// whose grants cannot be read now, or that the store does not hold as
/// managed after all, is left out.
async fn managed_room_viewable(
    state: &WebSocketState,
    room_jid: &jid::BareJid,
    requester: Option<&jid::BareJid>,
) -> bool {
    use crate::permissions::host_grant::{HostGrantAction, RoomGate};
    let Some(requester) = requester else {
        return false;
    };
    matches!(
        state
            .deps
            .app_state
            .host_grants
            .allows_as(
                room_jid,
                requester,
                &crate::permissions::host_grant::PrincipalEvidence::NoStream,
                HostGrantAction::View
            )
            .await,
        RoomGate::Managed(true)
    )
}

fn search_result_page(
    results: &[ChannelResult],
    rsm: Option<&RsmRequest>,
    default_limit: u32,
) -> (Vec<ChannelResult>, RsmResponse) {
    let limit = rsm
        .and_then(|rsm| rsm.max)
        .unwrap_or(default_limit)
        .clamp(1, 200) as usize;
    let (start, end) = search_page_window(results, limit, rsm);
    let page = results[start..end].to_vec();
    let count = u32::try_from(results.len()).unwrap_or(u32::MAX);
    let mut response = RsmResponse::new().with_count(count);
    if let Some(first) = page.first() {
        response = response.with_first(
            first.address.clone(),
            Some(u32::try_from(start).unwrap_or(u32::MAX)),
        );
    }
    if let Some(last) = page.last() {
        response = response.with_last(last.address.clone());
    }
    (page, response)
}

fn search_page_window(
    results: &[ChannelResult],
    limit: usize,
    rsm: Option<&RsmRequest>,
) -> (usize, usize) {
    let total = results.len();
    if total == 0 {
        return (0, 0);
    }
    let limit = limit.clamp(1, 200);
    if let Some(rsm) = rsm {
        if let Some(before) = rsm.before.as_deref() {
            let end = if before.is_empty() {
                total
            } else {
                cursor_position(results, before).unwrap_or(total)
            };
            let start = end.saturating_sub(limit);
            return (start, end);
        }
        if let Some(after) = rsm.after.as_deref() {
            let start = cursor_position(results, after)
                .map_or(0, |index| index.saturating_add(1))
                .min(total);
            return (start, start.saturating_add(limit).min(total));
        }
        if let Some(index) = rsm.index {
            let start = (index as usize).min(total);
            return (start, start.saturating_add(limit).min(total));
        }
    }
    (0, limit.min(total))
}

fn cursor_position(results: &[ChannelResult], cursor: &str) -> Option<usize> {
    results
        .iter()
        .position(|result| result.address.as_str() == cursor)
}

pub(super) async fn handle_user_search_iq(
    iq: &xmpp_parsers::iq::Iq,
    domain: &str,
    state: &WebSocketState,
    response_from: Option<&str>,
    response_to: Option<&str>,
) -> Vec<String> {
    match iq {
        xmpp_parsers::iq::Iq::Get { .. } => {
            let payload = Element::builder("query", "jabber:iq:search")
                .append(
                    Element::builder("instructions", "jabber:iq:search")
                        .append("Search users by username")
                        .build(),
                )
                .append(Element::builder("nick", "jabber:iq:search").build())
                .build();
            vec![build_iq_result_xml(
                iq.id(),
                response_from,
                response_to,
                Some(payload),
            )]
        }
        xmpp_parsers::iq::Iq::Set { payload: query, .. } => {
            let term = query
                .children()
                .find(|child| child.name() == "nick" && child.ns() == "jabber:iq:search")
                .map(|child| child.text())
                .unwrap_or_default();
            let term = term.trim();
            if term.is_empty() {
                return vec![build_iq_error_xml_typed(
                    iq.id(),
                    response_from,
                    response_to,
                    bad_request_iq_error("Malformed IQ payload."),
                )];
            }
            // The accounts of `domain` are on its tenant's database (ADR-0022).
            let tenant = state
                .tenant_for_domain(domain)
                .unwrap_or_else(|| state.default_tenant());
            let Some(accounts_db) = state.account_db_for(&tenant) else {
                return vec![build_iq_error_xml_typed(
                    iq.id(),
                    response_from,
                    response_to,
                    internal_server_error_iq_error("Internal server error."),
                )];
            };
            let users = match crate::auth::directory::search_local_accounts(
                accounts_db.global_actor(),
                domain,
                term,
                50,
            )
            .await
            {
                Ok(users) => users,
                Err(error) => {
                    warn!(%error, "Failed to search local users over WebSocket");
                    return vec![build_iq_error_xml_typed(
                        iq.id(),
                        response_from,
                        response_to,
                        internal_server_error_iq_error("Internal server error."),
                    )];
                }
            };
            let mut query = Element::builder("query", "jabber:iq:search");
            for user in users {
                let item = Element::builder("item", "jabber:iq:search")
                    .attr(
                        minidom::rxml::xml_ncname!("jid").to_owned(),
                        user.jid.to_string(),
                    )
                    .append(
                        Element::builder("nick", "jabber:iq:search")
                            .append(user.username)
                            .build(),
                    )
                    .build();
                query = query.append(item);
            }
            vec![build_iq_result_xml(
                iq.id(),
                response_from,
                response_to,
                Some(query.build()),
            )]
        }
        _ => vec![build_iq_error_xml_typed(
            iq.id(),
            response_from,
            response_to,
            bad_request_iq_error("Malformed IQ payload."),
        )],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn channel_results() -> Vec<ChannelResult> {
        [
            "a@muc.example",
            "b@muc.example",
            "c@muc.example",
            "d@muc.example",
        ]
        .into_iter()
        .map(ChannelResult::new)
        .collect()
    }

    #[test]
    fn channel_search_rsm_after_returns_page_with_total_count() {
        let rsm_request = RsmRequest::new().with_max(2).with_after("b@muc.example");
        let (page, rsm_response) = search_result_page(&channel_results(), Some(&rsm_request), 50);

        let addresses: Vec<_> = page.into_iter().map(|result| result.address).collect();
        assert_eq!(addresses, vec!["c@muc.example", "d@muc.example"]);
        assert_eq!(rsm_response.first.as_deref(), Some("c@muc.example"));
        assert_eq!(rsm_response.first_index, Some(2));
        assert_eq!(rsm_response.last.as_deref(), Some("d@muc.example"));
        assert_eq!(rsm_response.count, Some(4));
    }

    #[test]
    fn channel_search_rsm_before_empty_returns_last_page() {
        let rsm_request = RsmRequest::new().with_max(2).last_page();
        let (page, rsm_response) = search_result_page(&channel_results(), Some(&rsm_request), 50);

        let addresses: Vec<_> = page.into_iter().map(|result| result.address).collect();
        assert_eq!(addresses, vec!["c@muc.example", "d@muc.example"]);
        assert_eq!(rsm_response.first_index, Some(2));
        assert_eq!(rsm_response.count, Some(4));
    }

    #[test]
    fn channel_search_without_rsm_uses_default_page_limit() {
        let (page, rsm_response) = search_result_page(&channel_results(), None, 2);

        let addresses: Vec<_> = page.into_iter().map(|result| result.address).collect();
        assert_eq!(addresses, vec!["a@muc.example", "b@muc.example"]);
        assert_eq!(rsm_response.first_index, Some(0));
        assert_eq!(rsm_response.count, Some(4));
    }
}
