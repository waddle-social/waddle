//! Native client handles and the asynchronous command and transport driver.

use std::collections::{HashMap, VecDeque};
use std::future::{poll_fn, Future};
use std::pin::pin;
use std::task::Poll;

use minidom::Element;
use tokio::sync::{broadcast, mpsc, oneshot, watch};
use tokio::time::{self, Duration, Instant, MissedTickBehavior};

use crate::command::{IqResponder, XmppCommand};
use crate::config::ClientConfig;
use crate::display_names::DisplayNameDirectory;
use crate::error::{parse_stanza_error, ClientError, ClientResult};
use crate::event::{ClientEvent, ConnectionEvent, MessageDeliveryEvent, StreamManagementEvent};
use crate::request::{ClientRequest, StanzaId};
use crate::runtime::XmppRuntime;
use crate::state::{ClientState, SessionSnapshot};
use crate::stream_management::SmResumeState;
use crate::transport::{
    DefaultTransportFactory, TransportEvent, TransportMessage, TransportState, WebSocketTransport,
    WebSocketTransportFactory,
};

/// Async control plane for a live XMPP session.
///
/// Cheaply cloneable — all clones share the same underlying session.
#[derive(Clone, Debug)]
pub struct ClientHandle {
    commands: mpsc::Sender<XmppCommand>,
    events: broadcast::Sender<ClientEvent>,
    // The driver clones complete snapshots before publication and runs no
    // application callbacks under the watch lock.
    state: watch::Sender<SessionSnapshot>,
    display_names: DisplayNameDirectory,
}

impl ClientHandle {
    /// The display name last learned for `jid` from the stream (XEP-0172
    /// `<nick/>` on messages, room presence and archived messages) or from a
    /// directory search or vCard recorded into [`Self::display_names`].
    /// `None` when the account was never seen named: show the localpart.
    #[must_use]
    pub fn display_name(&self, jid: &jid::BareJid) -> Option<String> {
        self.display_names.display_name(jid)
    }

    /// The session's display-name directory, shared with the driver.
    #[must_use]
    pub fn display_names(&self) -> &DisplayNameDirectory {
        &self.display_names
    }

    /// Subscribe to the live event stream.
    #[must_use]
    pub fn events(&self) -> broadcast::Receiver<ClientEvent> {
        self.events.subscribe()
    }

    /// Current session snapshot.
    #[must_use]
    pub fn snapshot(&self) -> SessionSnapshot {
        self.state.borrow().clone()
    }

    /// Current high-level client state.
    #[must_use]
    pub fn state(&self) -> ClientState {
        self.snapshot().client_state()
    }

    /// Fire-and-forget: queue a raw stanza for sending.
    ///
    /// # Errors
    ///
    /// Returns `ClientError::Disconnected` if the driver command channel is closed.
    pub async fn send_stanza(&self, stanza: Element) -> ClientResult<()> {
        self.commands
            .send(XmppCommand::SendStanza(stanza))
            .await
            .map_err(|_| ClientError::Disconnected)
    }

    /// Default request-level timeout applied by [`Self::send_iq`].
    pub const DEFAULT_IQ_TIMEOUT: Duration = Duration::from_secs(30);

    /// Send an IQ stanza and await a correlated result or error response.
    ///
    /// Bounded by [`Self::DEFAULT_IQ_TIMEOUT`] so an unanswered IQ never hangs
    /// a caller indefinitely.
    ///
    /// # Errors
    ///
    /// Returns `ClientError::Disconnected` if the command channel or response channel closes; otherwise propagates the IQ timeout, stanza error, or transport failure reported by the driver.
    pub async fn send_iq(&self, stanza: Element) -> ClientResult<Element> {
        self.send_iq_with_timeout(stanza, Self::DEFAULT_IQ_TIMEOUT)
            .await
    }

    /// Send an IQ stanza and await a correlated result or error response within `timeout`.
    ///
    /// # Errors
    ///
    /// Returns `ClientError::Disconnected` if the command channel or response channel closes, `ClientError::IqTimeout` if `timeout` elapses before a reply arrives, or the stanza/transport error reported by the driver.
    pub async fn send_iq_with_timeout(
        &self,
        stanza: Element,
        timeout: Duration,
    ) -> ClientResult<Element> {
        let (reply, answer) = oneshot::channel();
        self.request(stanza, reply.into(), answer, timeout).await
    }

    /// Like [`Self::send_iq`], but for a session that can be replaced: once
    /// `retired` is true the driver drops the IQ instead of sending it, also
    /// when it was already queued and this future has not run since. An IQ
    /// the transport has already taken cannot be recalled.
    ///
    /// # Errors
    ///
    /// As [`Self::send_iq`]; an IQ dropped by the driver is `ClientError::Disconnected`.
    pub async fn send_iq_unless_retired(
        &self,
        stanza: Element,
        retired: watch::Receiver<bool>,
    ) -> ClientResult<Element> {
        let (reply, answer) = oneshot::channel();
        let responder = IqResponder::unless_retired(reply, retired);
        self.request(stanza, responder, answer, Self::DEFAULT_IQ_TIMEOUT)
            .await
    }

    async fn request(
        &self,
        stanza: Element,
        responder: IqResponder,
        answer: oneshot::Receiver<ClientResult<Element>>,
        timeout: Duration,
    ) -> ClientResult<Element> {
        self.commands
            .send(XmppCommand::SendIq { stanza, responder })
            .await
            .map_err(|_| ClientError::Disconnected)?;
        match time::timeout(timeout, answer).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err(ClientError::Disconnected),
            Err(_) => Err(ClientError::IqTimeout { timeout }),
        }
    }

    /// Request a clean disconnect.
    ///
    /// # Errors
    ///
    /// Returns `ClientError::Disconnected` if the driver command channel is closed.
    pub async fn disconnect(&self) -> ClientResult<()> {
        self.commands
            .send(XmppCommand::Disconnect)
            .await
            .map_err(|_| ClientError::Disconnected)
    }

    /// Construct a handle directly from its parts. Test-only — production code
    /// receives handles from [`ClientDriver::connect`] so that the accompanying
    /// driver task is guaranteed to be running.
    #[cfg(test)]
    pub(crate) fn from_parts(
        commands: mpsc::Sender<XmppCommand>,
        events: broadcast::Sender<ClientEvent>,
        state: watch::Sender<SessionSnapshot>,
    ) -> Self {
        Self {
            commands,
            events,
            state,
            display_names: DisplayNameDirectory::new(),
        }
    }
}

/// XMPP client factory: validates configuration and creates drivers.
#[derive(Debug, Clone)]
pub struct XmppClient {
    config: ClientConfig,
}

impl XmppClient {
    /// Validate configuration before creating a native client facade.
    ///
    /// # Errors
    ///
    /// Returns the configuration validation error for an invalid endpoint, origin, or resource.
    pub fn try_new(config: ClientConfig) -> ClientResult<Self> {
        config.validate()?;
        Ok(Self { config })
    }

    /// Borrow the validated configuration used by this client or runtime.
    #[must_use]
    pub fn config(&self) -> &ClientConfig {
        &self.config
    }

    /// Create a fresh runtime for standalone inspection or testing.
    ///
    /// # Errors
    ///
    /// Returns the configuration validation error for an invalid endpoint, origin, or resource.
    pub fn runtime(&self) -> ClientResult<XmppRuntime> {
        XmppRuntime::try_new(self.config.clone())
    }

    /// Create the native asynchronous client driver using the default WebSocket transport.
    ///
    /// # Errors
    ///
    /// Returns the configuration validation error for an invalid endpoint, origin, or resource.
    pub fn driver(&self) -> ClientResult<ClientDriver<DefaultTransportFactory>> {
        self.driver_with_factory(DefaultTransportFactory)
    }

    /// Create the asynchronous client driver using the supplied transport factory.
    ///
    /// # Errors
    ///
    /// Returns the configuration validation error for an invalid endpoint, origin, or resource.
    pub fn driver_with_factory<TFactory>(
        &self,
        transport_factory: TFactory,
    ) -> ClientResult<ClientDriver<TFactory>>
    where
        TFactory: WebSocketTransportFactory,
    {
        ClientDriver::try_new(self.config.clone(), transport_factory)
    }
}

/// Connects to the XMPP server and returns an async [`ClientHandle`].
pub struct ClientDriver<TFactory = DefaultTransportFactory>
where
    TFactory: WebSocketTransportFactory,
{
    runtime: XmppRuntime,
    transport_factory: TFactory,
}

impl<TFactory> ClientDriver<TFactory>
where
    TFactory: WebSocketTransportFactory,
{
    /// Create a client driver from validated configuration and the selected transport factory.
    ///
    /// # Errors
    ///
    /// Returns the configuration validation error for an invalid endpoint, origin, or resource.
    pub fn try_new(config: ClientConfig, transport_factory: TFactory) -> ClientResult<Self> {
        Ok(Self {
            runtime: XmppRuntime::try_new(config)?,
            transport_factory,
        })
    }

    /// Borrow the immutable configuration used to create this client or runtime.
    #[must_use]
    pub fn config(&self) -> &ClientConfig {
        self.runtime.config()
    }

    /// Record learned display names into `display_names`, so a host that
    /// reconnects keeps the names its earlier sessions learned.
    #[must_use]
    pub fn with_display_names(mut self, display_names: DisplayNameDirectory) -> Self {
        self.runtime = self.runtime.with_display_names(display_names);
        self
    }

    /// Connect to the server and return an async control-plane handle.
    ///
    /// Consumes the driver, spawns a background task that owns the transport,
    /// and returns a [`ClientHandle`] that can be cloned and used concurrently.
    ///
    /// # Errors
    ///
    /// Returns an error if the initial connect request cannot be queued or the
    /// transport connection fails. The handle is returned before authentication,
    /// resource binding and stream-management negotiation finish; their outcomes
    /// are reported asynchronously through client events.
    pub async fn connect(mut self) -> ClientResult<ClientHandle>
    where
        TFactory: Send + 'static,
    {
        // Transition bootstrap state before opening the transport.
        let _init_events = self.runtime.queue_request(ClientRequest::Connect)?;

        let transport = match self.transport_factory.connect(self.runtime.config()).await {
            Ok(t) => t,
            Err(e) => return Err(e),
        };

        let (cmd_tx, cmd_rx) = mpsc::channel::<XmppCommand>(64);
        let (evt_tx, _) = broadcast::channel::<ClientEvent>(2048);
        let state = watch::Sender::new(self.runtime.snapshot().clone());

        let handle = ClientHandle {
            commands: cmd_tx,
            events: evt_tx.clone(),
            state: state.clone(),
            display_names: self.runtime.display_names().clone(),
        };

        let task = DriverTask {
            runtime: self.runtime,
            transport,
            commands: cmd_rx,
            events: evt_tx,
            state,
            pending_iqs: HashMap::new(),
            deferred_commands: VecDeque::new(),
            explicit_disconnect: false,
            last_resume_state: None,
        };

        tokio::spawn(task.run());

        Ok(handle)
    }
}

/// Internal driver task: owns the transport and drives the session loop.
struct DriverTask {
    runtime: XmppRuntime,
    transport: Box<dyn WebSocketTransport>,
    commands: mpsc::Receiver<XmppCommand>,
    events: broadcast::Sender<ClientEvent>,
    state: watch::Sender<SessionSnapshot>,
    pending_iqs: HashMap<String, IqResponder>,
    deferred_commands: VecDeque<DeferredXmppCommand>,
    /// Set on [`XmppCommand::Disconnect`]. XEP-0198 forbids resuming
    /// across a clean close, so the snapshot publisher pins the
    /// broadcast state to `None` from that point on — mirroring the
    /// wasm driver's `explicit_disconnect` flag.
    explicit_disconnect: bool,
    /// Last broadcast XEP-0198 resume snapshot; publishing is deduped
    /// against it so subscribers only see actual state transitions.
    last_resume_state: Option<SmResumeState>,
}

enum DeferredXmppCommand {
    SendStanza(Element),
    SendIq {
        stanza: Element,
        responder: IqResponder,
    },
}

impl DriverTask {
    fn publish_snapshot(&self) {
        let snapshot = self.runtime.snapshot().clone();
        self.state.send_replace(snapshot);
    }

    async fn run(mut self) {
        // Publish the config-seeded resume state (if any) before the
        // first transport event, mirroring the wasm driver's snapshot
        // right after `queue_request(Connect)`.
        self.publish_resume_state_snapshot();

        // Process events the transport queued during connection setup.
        for event in self.transport.drain_events() {
            if !self.apply_transport_event(event).await {
                return;
            }
        }

        // The runtime owns XEP-0198 acknowledgement policy; the native host
        // only supplies a bounded clock pulse. Starting after one full period
        // avoids an artificial retry the moment this task is created.
        let mut stream_management_clock = time::interval_at(
            Instant::now() + Duration::from_millis(250),
            Duration::from_millis(250),
        );
        stream_management_clock.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let mut last_clock_pulse = None;

        loop {
            tokio::select! {
                _ = stream_management_clock.tick() => {
                    let now = chrono::Utc::now();
                    let previous_pulse = last_clock_pulse.replace(now);
                    if !self.pulse_stream_management_clock_at(previous_pulse, now).await {
                        return;
                    }
                }
                result = self.transport.next_event() => {
                    match result {
                        Ok(Some(event)) => {
                            if !self.apply_transport_event(event).await {
                                return;
                            }
                        }
                        Ok(None) => {
                            self.apply_transport_event(TransportEvent::Closed).await;
                            return;
                        }
                        Err(_) => {
                            self.apply_transport_event(
                                TransportEvent::StateChanged(TransportState::Failed),
                            )
                            .await;
                            self.apply_transport_event(TransportEvent::Closed).await;
                            return;
                        }
                    }
                }
                cmd = self.commands.recv() => {
                    match cmd {
                        Some(command) => {
                            if !self.handle_command(command).await {
                                return;
                            }
                        }
                        None => return,
                    }
                }
            }
        }
    }

    async fn handle_command(&mut self, command: XmppCommand) -> bool {
        match command {
            XmppCommand::SendStanza(stanza) => {
                if !self.runtime.can_send_app_stanza() {
                    self.deferred_commands
                        .push_back(DeferredXmppCommand::SendStanza(stanza));
                    return true;
                }

                self.send_stanza_command(stanza).await
            }
            XmppCommand::SendIq { stanza, responder } => {
                if !self.runtime.can_send_app_stanza() {
                    self.deferred_commands
                        .push_back(DeferredXmppCommand::SendIq { stanza, responder });
                    return true;
                }

                self.send_iq_command(stanza, responder).await
            }
            XmppCommand::Disconnect => {
                // Pin the resume snapshot to `None` BEFORE closing:
                // XEP-0198 resume must not be attempted across an
                // explicit `</stream>` close (wasm driver parity).
                self.explicit_disconnect = true;
                self.publish_resume_state_snapshot();
                if self.transport.close().await.is_err() {
                    self.mark_transport_closed().await;
                    return false;
                }
                // Drain close events so state reaches Disconnected before we exit.
                for event in self.transport.drain_events() {
                    self.apply_transport_event(event).await;
                }
                false
            }
        }
    }

    async fn send_stanza_command(&mut self, stanza: Element) -> bool {
        let maybe_message_id = message_delivery_stanza_id(&stanza);
        if let Err(error) = self
            .send_transport_message(TransportMessage::Element(stanza))
            .await
        {
            if let Some(stanza_id) = maybe_message_id {
                self.emit_message_delivery_failed(stanza_id);
            }
            if is_fatal_transport_error(&error) {
                self.mark_transport_closed().await;
                return false;
            }
        }
        true
    }

    async fn send_iq_command(&mut self, stanza: Element, responder: IqResponder) -> bool {
        self.prune_closed_pending_iqs();
        let id = stanza.attr("id").map(|s| s.to_string());
        let sent = {
            let mut send = pin!(self.send_transport_message(TransportMessage::Element(stanza)));
            // The first poll hands the IQ to the transport. Later ones only
            // wait for the write, and must not hold up a retirement.
            let handoff =
                poll_fn(|cx| Poll::Ready(responder.admit(|| send.as_mut().poll(cx)))).await;
            match handoff {
                None => return true,
                Some(Poll::Ready(sent)) => sent,
                Some(Poll::Pending) => send.await,
            }
        };
        match sent {
            Err(error) => {
                let _ = responder.send(Err(ClientError::Disconnected));
                if is_fatal_transport_error(&error) {
                    self.mark_transport_closed().await;
                    return false;
                }
                true
            }
            Ok(()) => match id {
                Some(id) => {
                    self.pending_iqs.insert(id, responder);
                    true
                }
                None => {
                    let _ = responder.send(Err(ClientError::Disconnected));
                    true
                }
            },
        }
    }

    fn prune_closed_pending_iqs(&mut self) {
        if !self.pending_iqs.is_empty() {
            self.pending_iqs
                .retain(|_, responder| !responder.is_closed());
        }
    }

    async fn flush_deferred_commands(&mut self) -> bool {
        while self.runtime.can_send_app_stanza() {
            let Some(command) = self.deferred_commands.pop_front() else {
                return true;
            };

            match command {
                DeferredXmppCommand::SendStanza(stanza) => {
                    if !self.send_stanza_command(stanza).await {
                        return false;
                    }
                }
                DeferredXmppCommand::SendIq { stanza, responder } => {
                    if !self.send_iq_command(stanza, responder).await {
                        return false;
                    }
                }
            }
        }
        true
    }

    /// Apply one transport event; returns `false` when the session is fully closed.
    async fn apply_transport_event(&mut self, event: TransportEvent) -> bool {
        let is_terminal = matches!(event, TransportEvent::Closed);

        let client_events = match self.runtime.apply_transport_event(event) {
            Ok(events) => events,
            Err(_) => {
                self.publish_snapshot();
                return false;
            }
        };
        self.publish_resume_state_snapshot();

        if !self.apply_client_events(client_events).await {
            return false;
        }

        if !self.flush_deferred_commands().await {
            self.publish_snapshot();
            return false;
        }

        self.publish_snapshot();
        !is_terminal
    }

    /// Route runtime-owned XEP-0198 clock events through exactly the same
    /// native event dispatcher and typed transport path as transport events.
    #[cfg(test)]
    async fn poll_stream_management_clock_at(
        &mut self,
        now: chrono::DateTime<chrono::Utc>,
    ) -> bool {
        self.pulse_stream_management_clock_at(None, now).await
    }

    async fn pulse_stream_management_clock_at(
        &mut self,
        previous_pulse: Option<chrono::DateTime<chrono::Utc>>,
        now: chrono::DateTime<chrono::Utc>,
    ) -> bool {
        self.prune_closed_pending_iqs();
        let client_events = self
            .runtime
            .pulse_stream_management_clock(previous_pulse, now);
        if !self.apply_client_events(client_events).await {
            return false;
        }

        self.publish_snapshot();
        true
    }

    async fn apply_client_events(&mut self, client_events: Vec<ClientEvent>) -> bool {
        if client_events.iter().any(|event| {
            matches!(
                event,
                ClientEvent::Connection(ConnectionEvent::CloseTransport)
            )
        }) {
            // Publish retirement before notifying subscribers or awaiting a
            // potentially stalled close. New sends must fail immediately.
            self.commands.close();
            self.publish_snapshot();
            self.publish_resume_state_snapshot();
        }
        for evt in client_events {
            if matches!(
                evt,
                ClientEvent::Connection(ConnectionEvent::CloseTransport)
            ) {
                let _ = self.dispatch_client_event(evt);
                // The runtime has already retired this stream. Do not wait
                // for another transport event to terminate the driver loop.
                let _ = self.transport.close_transport().await;
                self.mark_transport_closed().await;
                return false;
            }
            if let Some(msg) = self.dispatch_client_event(evt) {
                if let Err(error) = self.send_transport_message(msg).await {
                    if is_fatal_transport_error(&error) {
                        self.mark_transport_closed().await;
                    }
                    self.publish_snapshot();
                    return false;
                }
            }
        }
        true
    }

    async fn mark_transport_closed(&mut self) {
        if let Ok(client_events) = self.runtime.apply_transport_event(TransportEvent::Closed) {
            self.publish_resume_state_snapshot();
            for event in client_events {
                let _ = self.dispatch_client_event(event);
            }
        }
        self.publish_snapshot();
    }

    /// Dispatch one client event.
    ///
    /// * `OutboundMessage` — broadcast the event and return the message so the
    ///   caller can write it to the transport.
    /// * `IqResult` — silently resolve the pending IQ oneshot; never broadcast.
    /// * Everything else — broadcast and return `None`.
    fn dispatch_client_event(&mut self, event: ClientEvent) -> Option<TransportMessage> {
        match event {
            ClientEvent::Connection(ConnectionEvent::OutboundMessage(msg)) => {
                let msg_clone = msg.clone();
                let _ =
                    self.events
                        .send(ClientEvent::Connection(ConnectionEvent::OutboundMessage(
                            msg,
                        )));
                Some(msg_clone)
            }
            ClientEvent::Connection(ConnectionEvent::StreamManagement(
                StreamManagementEvent::Enabled { previd },
            )) => {
                let _ =
                    self.events
                        .send(ClientEvent::Connection(ConnectionEvent::StreamManagement(
                            StreamManagementEvent::Enabled { previd },
                        )));
                None
            }
            ClientEvent::Connection(ConnectionEvent::StreamManagement(
                StreamManagementEvent::Resumed { h },
            )) => {
                let _ =
                    self.events
                        .send(ClientEvent::Connection(ConnectionEvent::StreamManagement(
                            StreamManagementEvent::Resumed { h },
                        )));
                None
            }
            ClientEvent::Connection(ConnectionEvent::StreamManagement(
                StreamManagementEvent::AckReceived { h, progressed },
            )) => {
                let _ =
                    self.events
                        .send(ClientEvent::Connection(ConnectionEvent::StreamManagement(
                            StreamManagementEvent::AckReceived { h, progressed },
                        )));
                None
            }
            ClientEvent::Connection(ConnectionEvent::StreamManagement(
                StreamManagementEvent::Failed { condition },
            )) => {
                let _ =
                    self.events
                        .send(ClientEvent::Connection(ConnectionEvent::StreamManagement(
                            StreamManagementEvent::Failed { condition },
                        )));
                None
            }
            ClientEvent::Connection(ConnectionEvent::StreamManagement(event)) => {
                let _ =
                    self.events
                        .send(ClientEvent::Connection(ConnectionEvent::StreamManagement(
                            event,
                        )));
                None
            }
            ClientEvent::IqResult { id, element } => {
                if let Some(responder) = self.pending_iqs.remove(&id) {
                    let type_attr = element.attr("type").unwrap_or("").to_string();
                    let result = if type_attr == "result" {
                        Ok(element)
                    } else {
                        Err(ClientError::StanzaError(parse_stanza_error(&element)))
                    };
                    let _ = responder.send(result);
                }
                None
            }
            ClientEvent::IqCancelled { stanza_id } => {
                if let Some(responder) = self.pending_iqs.remove(stanza_id.as_str()) {
                    let _ = responder.send(Err(ClientError::RequestCancelled));
                }
                None
            }
            other => {
                let _ = self.events.send(other);
                None
            }
        }
    }

    async fn send_transport_message(&mut self, message: TransportMessage) -> ClientResult<()> {
        match message {
            TransportMessage::Close(_) => self.transport.close().await,
            TransportMessage::Element(element) => {
                self.transport
                    .send(TransportMessage::Element(element.clone()))
                    .await?;
                Ok(())
            }
            other => self.transport.send(other).await,
        }
    }

    /// Broadcast the current XEP-0198 resume snapshot when it differs
    /// from the last published one. Runs at the same semantic points
    /// the wasm driver refreshes its snapshot cell: once at task
    /// start, after every runtime transport transition, and (forced
    /// to `None`) on explicit disconnect. Deduped by value so the
    /// broadcast bus only carries actual transitions.
    fn publish_resume_state_snapshot(&mut self) {
        let resume_state = if self.explicit_disconnect {
            None
        } else {
            self.runtime.resume_state()
        };
        if resume_state == self.last_resume_state {
            return;
        }
        self.last_resume_state = resume_state.clone();
        let _ = self
            .events
            .send(ClientEvent::ResumeStateChanged(resume_state));
    }

    fn emit_message_delivery_failed(&self, stanza_id: StanzaId) {
        let _ = self
            .events
            .send(ClientEvent::MessageDelivery(MessageDeliveryEvent::Failed {
                stanza_id,
            }));
    }
}

fn message_delivery_stanza_id(element: &Element) -> Option<StanzaId> {
    if element.name() != "message" {
        return None;
    }

    element.attr("id").and_then(|id| StanzaId::try_new(id).ok())
}

fn is_fatal_transport_error(error: &ClientError) -> bool {
    if matches!(error, ClientError::TransportClosed) {
        return true;
    }

    #[cfg(all(feature = "native", not(target_arch = "wasm32")))]
    if matches!(
        error,
        ClientError::WebSocketWriteTimeout { .. } | ClientError::WebSocket(_)
    ) {
        return true;
    }

    false
}

#[cfg(test)]
mod tests;
