//! XEP-0198 §5: the runtime's no-progress reconnect preserves the server session.

#[path = "sm_resume_token_support/mod.rs"]
mod sm_resume_token_support;

use minidom::Element;
use std::collections::VecDeque;
use std::time::Duration;
use waddle_server::sm_persistence::DatabaseSmPersistence;
use waddle_ws_test_support::{TestServer, WsXmppClient};
use waddle_xmpp::stream_management::persistence::SmPersistenceStorage;
use waddle_xmpp_client::stream_management::{SmState, SM_PROGRESS_TIMEOUT_MS};
use waddle_xmpp_client::{
    AccessToken, ClientConfig, ClientEvent, ClientRequest, ClientResource, ConnectionConfig,
    ConnectionEvent, OAuthBearerConfig, SessionBinding, StreamManagementEvent, StreamOpen,
    TransportEvent, TransportMessage, TransportState, WebSocketConfig, XmppRuntime, NS_BIND,
    NS_SASL, NS_SM, NS_STREAMS,
};
use xmpp_parsers::message::{Id, Message, MessageType};

const ACCOUNTS: &[(&str, &str)] = &[("alice", "progress-timeout-password")];

fn runtime(server: &TestServer) -> XmppRuntime {
    XmppRuntime::try_new(
        ClientConfig::try_new(
            ConnectionConfig::new("localhost".parse().expect("server JID")),
            WebSocketConfig::try_new(server.ws_url().parse().expect("WebSocket URL"))
                .expect("transport config"),
            OAuthBearerConfig::try_new(
                "alice@localhost".parse().expect("account JID"),
                ClientResource::try_new("progress-timeout").expect("resource"),
                AccessToken::new("unused-by-SCRAM-harness"),
            )
            .expect("auth config"),
        )
        .expect("client config"),
    )
    .expect("runtime")
}

fn receive(runtime: &mut XmppRuntime, element: Element) -> Vec<ClientEvent> {
    runtime
        .apply_transport_event(TransportEvent::MessageReceived(TransportMessage::Element(
            element,
        )))
        .expect("runtime receives XML")
}

// The real socket is already authenticated by the shared SCRAM harness. The
// runtime currently supports OAUTHBEARER only, so reflect that successful auth
// into its public bootstrap events without sending a second SASL exchange.
// All SM negotiation, counting, timeout decisions and resume writes below are
// driven by the runtime itself and exchanged with the real server.
fn reflect_authenticated_transport(runtime: &mut XmppRuntime) -> Vec<ClientEvent> {
    runtime
        .queue_request(ClientRequest::Connect)
        .expect("connect request");
    runtime
        .apply_transport_event(TransportEvent::StateChanged(TransportState::Open))
        .expect("open transport");
    let open = StreamOpen::from_server("localhost".parse().expect("server JID"));
    runtime
        .apply_transport_event(TransportEvent::MessageReceived(TransportMessage::Open(
            open.clone(),
        )))
        .expect("initial stream open");
    receive(
        runtime,
        Element::builder("features", NS_STREAMS)
            .append(
                Element::builder("mechanisms", NS_SASL)
                    .append(
                        Element::builder("mechanism", NS_SASL)
                            .append("OAUTHBEARER")
                            .build(),
                    )
                    .build(),
            )
            .build(),
    );
    receive(runtime, Element::builder("success", NS_SASL).build());
    runtime
        .apply_transport_event(TransportEvent::MessageReceived(TransportMessage::Open(
            open,
        )))
        .expect("authenticated stream open");
    receive(
        runtime,
        Element::builder("features", NS_STREAMS)
            .append(Element::builder("bind", NS_BIND).build())
            .append(Element::builder("sm", NS_SM).build())
            .build(),
    )
}

async fn send(client: &mut WsXmppClient, message: &TransportMessage) {
    client
        .send(&waddle_xmpp_client::encode_message(message).expect("typed frame encoding"))
        .await
        .expect("WebSocket write");
}

async fn apply_writes(
    runtime: &mut XmppRuntime,
    client: &mut Option<WsXmppClient>,
    events: Vec<ClientEvent>,
) {
    let mut pending = VecDeque::from(events);
    while let Some(event) = pending.pop_front() {
        match event {
            ClientEvent::Connection(ConnectionEvent::OutboundMessage(message)) => {
                send(client.as_mut().expect("live transport"), &message).await;
                pending.extend(
                    runtime
                        .apply_transport_event(TransportEvent::MessageSent(message))
                        .expect("confirm transport write"),
                );
            }
            ClientEvent::Connection(ConnectionEvent::CloseTransport) => {
                // WsXmppClient::close() sends terminal XMPP <close/>. Disposing
                // only the socket implements this transport-only instruction.
                drop(client.take().expect("transport to retire"));
                runtime
                    .apply_transport_event(TransportEvent::Closed)
                    .expect("transport closed");
            }
            _ => {}
        }
    }
}

async fn recv(client: &mut WsXmppClient) -> Element {
    client
        .recv()
        .await
        .expect("server frame")
        .parse()
        .expect("server XML")
}
