use crate as waddle_server;

/// Model the room dispatcher's explicit canonical capture in synthetic plans.
pub(crate) fn capture_room_message(
    plan: &mut super::IngressPlan,
    message: &xmpp_parsers::message::Message,
) {
    plan.room_canonical_message = Some(Box::new(message.clone()));
}

include!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/it/ingress_support.rs"
));
