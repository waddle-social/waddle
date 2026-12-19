//! The log line a refused IQ request writes (#3720).

use super::{RefusalContext, ResponseBatch, Stanza};
use crate::server::routes::websocket::tests::muc::{captured_logs, CaptureWriter};
use std::sync::{Arc, Mutex};
use waddle_xmpp::xep::xep0166::unknown_session_condition;
use xmpp_parsers::iq::Iq;
use xmpp_parsers::jingle::{Action, Jingle, SessionId};
use xmpp_parsers::minidom::Element;
use xmpp_parsers::stanza_error::{DefinedCondition, ErrorType, StanzaError};

/// The log lines written, at DEBUG and above, while `request` is answered
/// with `error`.
fn logged(request: &Iq, error: StanzaError) -> String {
    let buffer = Arc::new(Mutex::new(Vec::new()));
    let _subscriber = tracing::subscriber::set_default(
        tracing_subscriber::fmt()
            .json()
            .with_max_level(tracing::Level::DEBUG)
            .with_writer(CaptureWriter(buffer.clone()))
            .finish(),
    );
    let reply = Iq::Error {
        from: request.to().cloned(),
        to: request.from().cloned(),
        id: request.id().to_string(),
        error,
        payload: None,
    };
    RefusalContext::of(request)
        .note_refusals(&ResponseBatch::from_frames([Stanza::Iq(Box::new(reply))]));
    captured_logs(&buffer)
}

fn jingle(action: Action) -> Iq {
    let payload: Element = Jingle::new(action, SessionId("sid-1".into())).into();
    Iq::Set {
        from: Some("alice@example.com/web".parse().expect("jid")),
        to: Some("room@muc.example.com/alice".parse().expect("jid")),
        id: "hang-up".to_owned(),
        payload,
    }
}

/// XEP-0166 `item-not-found` with `<unknown-session/>`, as the Jingle
/// handler answers a request for a session it does not know.
fn unknown_session() -> StanzaError {
    let mut error = StanzaError::new(
        ErrorType::Cancel,
        DefinedCondition::ItemNotFound,
        "en",
        "unknown Jingle session",
    );
    error.other = Some(unknown_session_condition());
    error
}

#[test]
fn a_hang_up_for_a_session_already_ended_is_not_a_warning() {
    // A group-call hang-up clears the Muji presence first, which ends the
    // session, so the terminate that follows always meets unknown-session.
    let logs = logged(&jingle(Action::SessionTerminate), unknown_session());
    assert!(!logs.contains("\"level\":\"WARN\""), "{logs}");
    assert!(logs.contains("\"level\":\"DEBUG\""), "{logs}");
    assert!(logs.contains("IQ request refused"), "{logs}");
}

#[test]
fn any_other_jingle_request_for_an_unknown_session_is_a_warning() {
    let logs = logged(&jingle(Action::SessionAccept), unknown_session());
    assert!(logs.contains("\"level\":\"WARN\""), "{logs}");
}

#[test]
fn a_hang_up_refused_for_another_reason_is_a_warning() {
    let forbidden = StanzaError::new(
        ErrorType::Auth,
        DefinedCondition::Forbidden,
        "en",
        "not a party to this session",
    );
    let logs = logged(&jingle(Action::SessionTerminate), forbidden);
    assert!(logs.contains("\"level\":\"WARN\""), "{logs}");
}
