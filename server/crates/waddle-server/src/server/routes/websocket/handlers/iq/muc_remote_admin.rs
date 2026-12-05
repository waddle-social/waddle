//! Room administration asked by a principal at another server (ADR-0020
//! D10, with D1 and D8 at the effect boundary): XEP-0045 `muc#admin` and
//! `muc#owner`, and XEP-0425 moderation.
//!
//! The requests run through the handlers a session's requests run through.
//! What differs is who the requester is to every decision they take: no
//! session of this deployment, and the evidence of the inbound S2S stream
//! that carried the request in place of none. A room an enrolled scope
//! manages decides from its canonical grants as honoured for that
//! evidence, behind the revocation fence; any other room from the standing
//! it holds for the requester, honoured as the effect boundary says. A
//! remote principal therefore administers a room only from a trusted home
//! on a `pkix` stream, and everyone else is refused as XEP-0045 says
//! (`forbidden`).

use jid::FullJid;
use xmpp_parsers::iq::Iq;

use super::dispatch::IqHandlerContext;
use super::muc_owner_moderation::{handle_muc_owner_and_moderation_iq_as, RoomRequester};
use super::{handle_muc_admin_iq, ResponseBatch, WebSocketState};
use crate::permissions::host_grant::PrincipalEvidence;
use crate::server::routes::websocket::tenancy::TenantContext;

/// The addresses a request is answered between: from the address it was
/// sent to, to its sender.
fn answered_between(iq: &Iq) -> (Option<String>, Option<String>) {
    (
        iq.to().map(ToString::to_string),
        iq.from().map(ToString::to_string),
    )
}

/// The tenant the room `iq` is addressed to belongs to, or `None` when it is
/// addressed to no room of a tenant of this process: a request is never
/// decided as the default tenant's for want of a tenant of its own.
fn room_tenant(state: &WebSocketState, iq: &Iq) -> Option<TenantContext> {
    state.tenant_for_address(&iq.to()?.to_bare())
}

/// A `muc#admin` request of `requester`, decided on `evidence`. `None` when
/// it is addressed to no room of a tenant of this process.
pub(crate) async fn muc_admin_for_remote(
    state: &WebSocketState,
    iq: &Iq,
    requester: &FullJid,
    evidence: &PrincipalEvidence,
) -> Option<ResponseBatch> {
    let (to, from) = answered_between(iq);
    // The room's own tenant answers for it.
    let tenant = room_tenant(state, iq)?;
    Some(
        handle_muc_admin_iq(
            iq,
            tenant.services().muc.as_str(),
            state,
            Some(requester),
            evidence,
            to.as_deref(),
            from.as_deref(),
        )
        .await,
    )
}

/// A `muc#owner` request (configuration or destruction) or a XEP-0425
/// moderation request of `requester`, decided on `evidence`. The batch is
/// empty for an IQ that is neither, and `None` for one addressed to no room
/// of a tenant of this process.
pub(crate) async fn muc_owner_or_moderation_for_remote(
    state: &WebSocketState,
    iq: &Iq,
    requester: &FullJid,
    evidence: &PrincipalEvidence,
) -> Option<ResponseBatch> {
    let (to, from) = answered_between(iq);
    let (payload_ns, has_destroy) = match iq {
        Iq::Get { payload, .. } => (payload.ns(), false),
        Iq::Set { payload, .. } => (
            payload.ns(),
            payload
                .get_child("destroy", waddle_xmpp::muc::NS_MUC_OWNER)
                .is_some(),
        ),
        Iq::Result { .. } | Iq::Error { .. } => return Some(ResponseBatch::default()),
    };
    let tenant = room_tenant(state, iq)?;
    let domains = tenant.services();
    let context = IqHandlerContext {
        iq,
        id: iq.id(),
        payload_ns: payload_ns.as_str(),
        target_to: to.as_deref(),
        has_destroy,
        domain: tenant.domain(),
        muc_domain: domains.muc.as_str(),
        upload_domain: domains.upload.as_str(),
        spaces_domain: domains.spaces.as_str(),
        community_domain: domains.community.as_str(),
        extensions_domain: domains.extensions.as_str(),
        push_domain: domains.push.as_str(),
        response_from: to.as_deref(),
        response_to: from.as_deref(),
    };
    Some(
        handle_muc_owner_and_moderation_iq_as(
            context,
            state,
            RoomRequester {
                jid: Some(requester),
                // A remote principal holds no session here, and nothing a
                // session's request writes for its account is written for it.
                session: None,
                evidence: *evidence,
            },
        )
        .await,
    )
}

#[cfg(all(test, feature = "test-support"))]
mod tests {
    use std::str::FromStr;

    use jid::{FullJid, Jid};
    use xmpp_parsers::minidom::Element;

    use super::*;
    use crate::server::tenancy_bootstrap::{TenantFederationSpec, TenantManifestSpec};

    fn tenant(tenant_id: &str) -> TenantManifestSpec {
        TenantManifestSpec {
            tenant_id: tenant_id.to_owned(),
            openfga_store_id: None,
            openfga_model_id: None,
            admins: vec![format!("admin@{tenant_id}")],
            placement_mode: None,
            hostnames: vec![tenant_id.to_owned()],
            auth_providers: Vec::new(),
            cors_origins: Vec::new(),
            gif_proxy_origin: None,
            federation: TenantFederationSpec::default(),
            rooms: None,
            ..Default::default()
        }
    }

    fn admin_get(room: Option<&str>) -> Iq {
        let query = Element::builder("query", waddle_xmpp::muc::NS_MUC_ADMIN)
            .attr(
                xmpp_parsers::minidom::rxml::xml_ncname!("affiliation").to_owned(),
                "owner",
            )
            .build();
        Iq::Get {
            from: None,
            to: room.map(|room| Jid::from_str(room).expect("room jid")),
            id: "admin-1".to_owned(),
            payload: query,
        }
    }

    /// A request addressed to a room of no tenant of this process is not
    /// decided as the default tenant's: it is refused, whoever asks.
    #[tokio::test]
    async fn a_remote_request_for_an_unhosted_room_is_not_the_default_tenants() {
        let state = crate::test_support::websocket_state_with_tenants(&[
            tenant("example.com"),
            tenant("rawkode.chat"),
        ])
        .await;
        let requester = FullJid::from_str("mallory@elsewhere.test/r").expect("requester");
        let evidence = PrincipalEvidence::NoStream;
        let unhosted = admin_get(Some("lounge@muc.unhosted.test"));
        assert!(
            muc_admin_for_remote(&state, &unhosted, &requester, &evidence)
                .await
                .is_none()
        );
        assert!(
            muc_owner_or_moderation_for_remote(&state, &unhosted, &requester, &evidence)
                .await
                .is_none()
        );
        let unaddressed = admin_get(None);
        assert!(
            muc_admin_for_remote(&state, &unaddressed, &requester, &evidence)
                .await
                .is_none()
        );
        // A room of a non-default tenant is that tenant's to answer.
        let hosted = admin_get(Some("lounge@muc.rawkode.chat"));
        assert!(muc_admin_for_remote(&state, &hosted, &requester, &evidence)
            .await
            .is_some());
    }
}
