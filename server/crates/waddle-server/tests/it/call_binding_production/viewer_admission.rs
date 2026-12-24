//! #1585: the admission behind a room call's join token records the same
//! voice the token grants. Through the production Jingle publication and
//! the provider's `participant_joined` webhook, a moderated room's visitor
//! joins the audit trail as a viewer and an occupant with voice as a
//! publisher.

use std::sync::Arc;

use jid::BareJid;
use minidom::Element;
use waddle_server::audit_trail::{AccountSubject, AuditResult, CallAuditEvent, CallParticipant};
use waddle_server::test_support::livekit_application_router;
use waddle_sfu::{CallId, MediaAccess, ParticipantAttributes, VideoGrant};
use waddle_ws_test_support::iq::send_stanza;
use waddle_ws_test_support::WsXmppClient;
use waddle_xmpp::muc::admin::NS_MUC_OWNER;
use waddle_xmpp::muc::owner::MUC_ROOMCONFIG_NS;
use waddle_xmpp::ns::JABBER_CLIENT;
use waddle_xmpp::xep::xep0004::{DataForm, Field, FormType, ToElement};
use waddle_xmpp::xep::xep0166::NS_JINGLE;
use waddle_xmpp::xep::xep_waddle_livekit_transport::{
    WaddleLiveKitTransport, NS_WADDLE_LIVEKIT_TRANSPORT,
};

use super::participant_notices::{full_jid, join_call, join_room, room, Fixture};
use super::{audit_records, deliver_audit_webhook, manifest, SECRET};

/// Make the room moderated, so an occupant without an affiliation joins as
/// a visitor without voice (XEP-0045 §7.1.1).
pub(super) async fn moderate(owner: &mut WsXmppClient) {
    let form = DataForm::new(FormType::Submit)
        .add_field(Field::form_type(MUC_ROOMCONFIG_NS))
        .add_field(Field::boolean("muc#roomconfig_moderatedroom", true));
    let id = "moderate-room";
    let iq = Element::builder("iq", JABBER_CLIENT)
        .attr(minidom::rxml::xml_ncname!("type").to_owned(), "set")
        .attr(minidom::rxml::xml_ncname!("id").to_owned(), id)
        .attr(
            minidom::rxml::xml_ncname!("to").to_owned(),
            room().to_string(),
        )
        .append(
            Element::builder("query", NS_MUC_OWNER)
                .append(form.to_element())
                .build(),
        )
        .build();
    send_stanza(owner, iq).await;
    let reply = owner
        .recv_matching(|frame| {
            frame
                .parse::<Element>()
                .is_ok_and(|element| element.name() == "iq" && element.attr("id") == Some(id))
        })
        .await
        .expect("room configuration reply");
    let reply: Element = reply.parse().expect("reply XML");
    assert_eq!(reply.attr("type"), Some("result"), "{reply:?}");
}

/// The grant and the binding attributes of the join token in `frames`.
fn issued(frames: &[String]) -> (VideoGrant, ParticipantAttributes) {
    let token = frames
        .iter()
        .filter_map(|frame| frame.parse::<Element>().ok())
        .filter_map(|element| {
            let transport = element
                .get_child("jingle", NS_JINGLE)?
                .children()
                .find_map(|content| content.get_child("transport", NS_WADDLE_LIVEKIT_TRANSPORT))?;
            match WaddleLiveKitTransport::try_from(transport) {
                Ok(WaddleLiveKitTransport::Issued(issued)) => Some(issued.token),
                _ => None,
            }
        })
        .next_back()
        .expect("issued join token");
    #[derive(serde::Deserialize)]
    struct Claims {
        video: VideoGrant,
        attributes: ParticipantAttributes,
    }
    let claims = jsonwebtoken::decode::<Claims>(
        token.as_str(),
        &jsonwebtoken::DecodingKey::from_secret(SECRET.as_bytes()),
        &jsonwebtoken::Validation::new(jsonwebtoken::Algorithm::HS256),
    )
    .expect("verify signed token")
    .claims;
    (claims.video, claims.attributes)
}

/// Deliver the provider's report that `client` joined with its token.
async fn provider_reports_join(
    app: &axum::Router,
    client: &WsXmppClient,
    attributes: &ParticipantAttributes,
    participant_sid: &str,
) {
    let status = deliver_audit_webhook(
        app,
        serde_json::json!({
            "event": "participant_joined",
            "id": format!("EV_{participant_sid}"),
            "createdAt": chrono::Utc::now().timestamp().to_string(),
            "room": {"name": room().to_string(), "sid": "RM_viewer_admission"},
            "participant": {
                "identity": full_jid(client).to_string(),
                "sid": participant_sid,
                "attributes": attributes,
            }
        }),
    )
    .await;
    assert_eq!(status, axum::http::StatusCode::OK);
}

/// What the trail says the account could do when it joined.
fn joined_as(
    records: &[waddle_server::audit_trail::AuditRecord],
    account: &BareJid,
) -> Vec<MediaAccess> {
    records
        .iter()
        .filter_map(|record| match record.event() {
            CallAuditEvent::ParticipantJoined {
                subject:
                    CallParticipant::Member(AccountSubject {
                        account: joined, ..
                    }),
                media_access,
                result: AuditResult::Succeeded,
                ..
            } if joined == account => Some(media_access.expect("recorded media access")),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn a_moderated_rooms_visitor_joins_the_audit_trail_as_a_viewer() {
    let fixture = Fixture::with_tenant(&manifest(true)).await;
    let app = livekit_application_router(Arc::clone(&fixture.state));
    let mut alice = fixture.creator().await;
    moderate(&mut alice).await;
    let mut vera = fixture.client("vera").await;
    join_room(&mut vera, "vera").await;

    // The room's owner is its moderator and has voice; the unaffiliated
    // occupant of a moderated room is a visitor without it.
    let (alice_grant, alice_attributes) = issued(&join_call(&mut alice, "viewer-owner").await);
    let (vera_grant, vera_attributes) = issued(&join_call(&mut vera, "viewer-visitor").await);
    assert!(alice_grant.can_publish);
    assert!(!vera_grant.can_publish && vera_grant.can_subscribe);

    provider_reports_join(&app, &alice, &alice_attributes, "PA_alice").await;
    provider_reports_join(&app, &vera, &vera_attributes, "PA_vera").await;

    let call = CallId::try_new(room().to_string()).expect("call ID");
    let records = audit_records(&fixture.database, &call).await;
    assert_eq!(
        joined_as(&records, &full_jid(&alice).to_bare()),
        [MediaAccess::Publisher],
        "{records:?}"
    );
    assert_eq!(
        joined_as(&records, &full_jid(&vera).to_bare()),
        [MediaAccess::Viewer],
        "{records:?}"
    );
}
