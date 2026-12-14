//! Decodes real-shaped LiveKit (v1.11 ProtoJSON) webhook bodies through the
//! signature-verified path: `int64` fields arrive as decimal strings.

use base64::engine::general_purpose::STANDARD as Base64Standard;
use base64::Engine;
use jsonwebtoken::{encode, EncodingKey, Header};
use sha2::{Digest, Sha256};
use waddle_sfu::{verify_webhook_signature, ApiSecret, LiveKitWebhookEvent};

fn verify_fixture(name: &str) -> LiveKitWebhookEvent {
    let path = format!(
        "{}/tests/fixtures/livekit-webhooks/{name}.json",
        env!("CARGO_MANIFEST_DIR")
    );
    let body = std::fs::read(&path).expect("read fixture");
    let secret = ApiSecret::from_text("test-secret-with-at-least-32-bytes-of-entropy")
        .expect("secret meets length minimum");
    let now = chrono::Utc::now().timestamp();
    let claims = serde_json::json!({
        "sha256": Base64Standard.encode(Sha256::digest(&body)),
        "exp": now + 60,
        "iat": now,
    });
    let jwt = encode(
        &Header::default(),
        &claims,
        &EncodingKey::from_secret(secret.as_bytes()),
    )
    .expect("sign JWT");
    verify_webhook_signature(&secret, Some(&format!("Bearer {jwt}")), &body)
        .unwrap_or_else(|e| panic!("{name} failed to verify/decode: {e}"))
}

#[test]
fn participant_events_decode_with_string_created_at() {
    for (name, created_at) in [
        ("participant_joined", 1782907200),
        ("participant_left", 1782907260),
        ("participant_connection_aborted", 1782907270),
    ] {
        let env = match verify_fixture(name) {
            LiveKitWebhookEvent::ParticipantJoined(e)
            | LiveKitWebhookEvent::ParticipantLeft(e)
            | LiveKitWebhookEvent::ParticipantConnectionAborted(e) => e,
            other => panic!("{name}: unexpected variant {other:?}"),
        };
        assert_eq!(env.created_at, Some(created_at), "{name}");
        assert_eq!(
            env.id.as_deref(),
            Some(format!("EV_fixture_{name}").as_str())
        );
        assert!(
            matches!(env.room.name, waddle_sfu::WebhookRoom::Call(ref id) if id.as_str() == "general@muc.test")
        );
        assert_eq!(env.participant.identity, "alice@waddle.test/desktop");
    }
}

#[test]
fn room_finished_decodes_with_string_created_at() {
    match verify_fixture("room_finished") {
        LiveKitWebhookEvent::RoomFinished(env) => {
            assert_eq!(env.created_at, Some(1782907320));
            assert!(
                matches!(env.room.name, waddle_sfu::WebhookRoom::Call(ref id) if id.as_str() == "general@muc.test")
            );
        }
        other => panic!("unexpected variant {other:?}"),
    }
}
