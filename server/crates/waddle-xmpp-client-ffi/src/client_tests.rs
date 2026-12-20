use std::sync::{Arc, Mutex as StdMutex};

use tokio::sync::broadcast;
use waddle_xmpp_client::{
    ClientEvent, ConnectionEvent, LifecycleEvent, SessionPhase, SessionSnapshot,
    StreamErrorCondition,
};

use crate::{
    forward_events, WaddleClient, WaddleClientEvent, WaddleConfig, WaddleEncryptedFile,
    WaddleError, WaddleEventListener, WaddleSendMessageOutcome, WaddleSendOptions,
    WaddleSharedFile,
};

#[derive(Clone, Default)]
struct RecordingListener {
    errors: Arc<StdMutex<Vec<String>>>,
}

impl RecordingListener {
    fn errors(&self) -> Vec<String> {
        self.errors.lock().unwrap().clone()
    }
}

impl WaddleEventListener for RecordingListener {
    fn on_event(&self, event: WaddleClientEvent) {
        if let WaddleClientEvent::Error { description } = event {
            self.errors.lock().unwrap().push(description);
        }
    }
}

fn test_client(listener: RecordingListener) -> Arc<WaddleClient> {
    Arc::new(WaddleClient {
        config: WaddleConfig {
            server_url: "wss://xmpp.waddle.test".to_string(),
            jid: "alice@waddle.test".to_string(),
            access_token: "token".to_string(),
            resource: "test".to_string(),
            resumable: true,
        },
        listener: Arc::new(Box::new(listener) as Box<dyn WaddleEventListener>),
        handle: tokio::sync::Mutex::new(None),
        inbox_query_gate: tokio::sync::Mutex::new(()),
        display_names: waddle_xmpp_client::DisplayNameDirectory::new(),
        services: tokio::sync::Mutex::default(),
        remote_spaces: Default::default(),
    })
}

fn invalid_send_options() -> WaddleSendOptions {
    WaddleSendOptions {
        shared_files: vec![WaddleSharedFile {
            url: "https://cdn.waddle.test/file.enc".to_string(),
            name: None,
            media_type: None,
            size: None,
            width: None,
            height: None,
            desc: None,
            hashes: Vec::new(),
            disposition: "attachment".to_string(),
            encrypted: Some(WaddleEncryptedFile {
                cipher: "urn:waddle:not-a-cipher".to_string(),
                key_b64: "key".to_string(),
                iv_b64: "iv".to_string(),
                hashes: Vec::new(),
                sources: vec!["https://cdn.waddle.test/file.enc".to_string()],
            }),
        }],
        ..WaddleSendOptions::default()
    }
}

#[tokio::test]
async fn send_chat_message_reports_not_connected_as_typed_outcome() {
    let listener = Arc::new(RecordingListener::default());
    let client = test_client((*listener).clone());

    let outcome = client
        .send_chat_message("bob@waddle.test".to_string(), "hello".to_string(), None)
        .await;

    assert_eq!(outcome, WaddleSendMessageOutcome::NotConnected);
    assert_eq!(listener.errors(), vec!["Not connected"]);
}

#[tokio::test]
async fn send_groupchat_message_reports_invalid_options_as_typed_outcome() {
    let listener = Arc::new(RecordingListener::default());
    let client = test_client((*listener).clone());

    let outcome = client
        .send_groupchat_message(
            "room@muc.waddle.test".to_string(),
            "hello".to_string(),
            Some(invalid_send_options()),
        )
        .await;

    assert_eq!(outcome, WaddleSendMessageOutcome::InvalidOptions);
    assert!(
        listener
            .errors()
            .first()
            .is_some_and(|error| error.contains("unknown cipher")),
        "expected invalid cipher diagnostic"
    );
}

#[tokio::test]
async fn send_chat_message_reports_invalid_options_as_typed_outcome() {
    let listener = Arc::new(RecordingListener::default());
    let client = test_client((*listener).clone());

    let outcome = client
        .send_chat_message(
            "bob@waddle.test".to_string(),
            "hello".to_string(),
            Some(invalid_send_options()),
        )
        .await;

    assert_eq!(outcome, WaddleSendMessageOutcome::InvalidOptions);
    assert!(
        listener
            .errors()
            .first()
            .is_some_and(|error| error.contains("unknown cipher")),
        "expected invalid cipher diagnostic"
    );
}

#[tokio::test]
async fn send_chat_message_reports_invalid_recipient_as_typed_outcome() {
    let listener = Arc::new(RecordingListener::default());
    let client = test_client((*listener).clone());

    let outcome = client
        .send_chat_message("not a jid".to_string(), "hello".to_string(), None)
        .await;

    assert_eq!(outcome, WaddleSendMessageOutcome::InvalidRecipient);
    assert!(
        listener
            .errors()
            .first()
            .is_some_and(|error| error.contains("invalid peer JID")),
        "expected invalid peer JID diagnostic"
    );
}

#[tokio::test]
async fn send_groupchat_message_reports_invalid_recipient_as_typed_outcome() {
    let listener = Arc::new(RecordingListener::default());
    let client = test_client((*listener).clone());

    let outcome = client
        .send_groupchat_message("not a room".to_string(), "hello".to_string(), None)
        .await;

    assert_eq!(outcome, WaddleSendMessageOutcome::InvalidRecipient);
    assert!(
        listener
            .errors()
            .first()
            .is_some_and(|error| error.contains("invalid room JID")),
        "expected invalid room JID diagnostic"
    );
}

#[tokio::test]
async fn search_room_history_returns_empty_page_when_not_connected() {
    let listener = Arc::new(RecordingListener::default());
    let client = test_client((*listener).clone());

    let page = client
        .search_room_history("room@muc.waddle.test".to_string(), "needle".to_string(), 25)
        .await;

    assert!(page.messages.is_empty());
    assert!(page.first_id.is_none());
    assert!(page.last_id.is_none());
    assert!(!page.is_complete);
    assert_eq!(listener.errors(), vec!["Not connected"]);
}

#[tokio::test]
async fn room_pin_permission_reports_not_connected() {
    let client = test_client(RecordingListener::default());
    let result = client
        .room_pin_permission("room@muc.waddle.test".to_string())
        .await;
    assert!(matches!(result, Err(WaddleError::NotConnected)));
}

#[tokio::test]
async fn room_pin_permission_rejects_a_room_that_is_no_bare_jid() {
    let client = test_client(RecordingListener::default());
    let result = client.room_pin_permission("not a jid@@".to_string()).await;
    assert!(matches!(result, Err(WaddleError::InvalidJid)));
}

#[tokio::test]
async fn fetch_room_thread_history_reports_not_connected() {
    let client = test_client(RecordingListener::default());

    let result = client
        .fetch_room_thread_history(
            "room@muc.waddle.test".to_string(),
            "thread-1".to_string(),
            25,
            None,
        )
        .await;

    assert!(matches!(result, Err(WaddleError::NotConnected)));
}

#[tokio::test]
async fn fetch_room_thread_history_rejects_bad_arguments_before_sending() {
    let client = test_client(RecordingListener::default());

    let bad_room = client
        .fetch_room_thread_history("not a jid@@".to_string(), "thread-1".to_string(), 25, None)
        .await;
    assert!(matches!(bad_room, Err(WaddleError::InvalidJid)));

    let blank_thread = client
        .fetch_room_thread_history(
            "room@muc.waddle.test".to_string(),
            "  ".to_string(),
            25,
            None,
        )
        .await;
    assert!(matches!(blank_thread, Err(WaddleError::InvalidArgument)));

    let empty_cursor = client
        .fetch_room_thread_history(
            "room@muc.waddle.test".to_string(),
            "thread-1".to_string(),
            25,
            Some(String::new()),
        )
        .await;
    assert!(matches!(empty_cursor, Err(WaddleError::InvalidArgument)));
}

#[tokio::test]
async fn search_dm_history_returns_empty_page_when_not_connected() {
    let listener = Arc::new(RecordingListener::default());
    let client = test_client((*listener).clone());

    let page = client
        .search_dm_history("bob@waddle.test".to_string(), "needle".to_string(), 25)
        .await;

    assert!(page.messages.is_empty());
    assert!(page.first_id.is_none());
    assert!(page.last_id.is_none());
    assert!(!page.is_complete);
    assert_eq!(listener.errors(), vec!["Not connected"]);
}

/// Names the stream-lifecycle events in the order the app hears them.
#[derive(Default)]
struct StreamListener(StdMutex<Vec<&'static str>>);

impl WaddleEventListener for StreamListener {
    fn on_event(&self, event: WaddleClientEvent) {
        self.0.lock().unwrap().push(match event {
            WaddleClientEvent::Disconnected => "disconnected",
            WaddleClientEvent::StreamConflict => "conflict",
            _ => "other",
        });
    }
}

async fn heard_from_stream(stream: Vec<ClientEvent>) -> Vec<&'static str> {
    let (sender, receiver) = broadcast::channel(8);
    for event in stream {
        assert!(sender.send(event).is_ok());
    }
    let listener = StreamListener::default();
    // The sender stays open, as the handle the client keeps does.
    forward_events(receiver, "alice@waddle.test", &listener, |_| {}).await;
    listener.0.into_inner().unwrap()
}

fn conflict() -> ClientEvent {
    ClientEvent::Connection(ConnectionEvent::StreamError {
        condition: StreamErrorCondition::Conflict,
        detail: None,
    })
}

fn stream_ended() -> ClientEvent {
    let mut snapshot = SessionSnapshot::new();
    snapshot.phase = SessionPhase::Disconnected;
    ClientEvent::Lifecycle(LifecycleEvent::StateChanged(snapshot))
}

#[tokio::test]
async fn a_conflict_on_the_live_stream_is_reported_before_its_end() {
    let heard = heard_from_stream(vec![conflict(), stream_ended()]).await;

    assert_eq!(heard, ["conflict", "disconnected"]);
}

/// Reconnecting binds the same full JID, so the server ends the stream we
/// gave up on with a conflict. It must not count against the new stream.
#[tokio::test]
async fn a_conflict_on_a_stream_we_already_left_is_not_reported() {
    let heard = heard_from_stream(vec![stream_ended(), conflict()]).await;

    assert_eq!(heard, ["disconnected"]);
}
