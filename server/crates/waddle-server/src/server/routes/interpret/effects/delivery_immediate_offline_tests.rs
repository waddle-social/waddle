//! Ordinary offline delivery requires the ingress transaction arm.
use super::super::{execute, Deps, EffectOutcome, ExternalDeliveryEffect};
use crate::notification_outbox::{direct_candidate_from_envelope, NotificationOutboxStore};
use crate::pending_delivery::DatabasePendingDeliveryStorage;
use crate::server::routes::websocket::tests as socket_tests;
use std::sync::Arc;
use waddle_xmpp::pending_delivery::storage::PendingDeliveryStorage;
use waddle_xmpp::pending_delivery::{PendingPayload, PendingRow, PendingRowId, QuotaPolicy};

fn offline_row() -> (PendingRow, xmpp_parsers::message::Message) {
    let recipient: jid::BareJid = format!("immediate-{}@example.com", uuid::Uuid::new_v4())
        .parse()
        .expect("recipient");
    let archive = waddle_xmpp_core::xep0359::StanzaId::new(
        uuid::Uuid::new_v4().to_string(),
        recipient.clone().into(),
    );
    let mut message = xmpp_parsers::message::Message::new(Some(recipient.clone().into()));
    message.from = Some("alice@example.com/phone".parse().expect("sender"));
    message.type_ = xmpp_parsers::message::MessageType::Chat;
    message.bodies.insert(
        xmpp_parsers::message::Lang(String::new()),
        "extension offline message".into(),
    );
    (
        PendingRow {
            id: PendingRowId::fresh(),
            recipient,
            original_receipt_at: chrono::Utc::now(),
            payload: PendingPayload::Archived(archive),
            flushed_in_session: None,
            outbound_sequence: None,
        },
        message,
    )
}
