//! Internal commands and result channels used by the browser client driver.

use super::{
    apply_pagehide_message_sent, js_error, oneshot, publish_resume_state_snapshot, wasm_bindgen,
    AvatarRequestFailure, ClientError, ClientEvent, ConnectionEvent, DeferredWasmCommand,
    DriverResult, Element, JsValue, PagehideAckRequest, PagehideCommandCompletion, Rc, RefCell,
    SmState, StreamClose, TransportMessage, WaddleClientInner, WaddleSendMessageOutcome,
    WasmCommand, WasmDriverCore,
};
use crate::state::InboxPage;
use waddle_xmpp_client::error::ApplicationCondition;

pub(crate) async fn send_stanza_command(
    inner: Rc<RefCell<WaddleClientInner>>,
    stanza: Element,
) -> Result<(), JsValue> {
    let (responder, rx) = oneshot::channel();
    enqueue_command(&inner, WasmCommand::SendStanza { stanza, responder }).await?;
    rx.await
        .map_err(|_| js_error("client is disconnected"))?
        .map_err(|err| js_error(err.to_string()))
}

pub(crate) async fn send_message_stanza_command(
    inner: Rc<RefCell<WaddleClientInner>>,
    stanza: Element,
) -> Result<(), WaddleSendMessageOutcome> {
    let (responder, rx) = oneshot::channel();
    enqueue_command(&inner, WasmCommand::SendStanza { stanza, responder })
        .await
        .map_err(|_| WaddleSendMessageOutcome::NotConnected)?;
    rx.await
        .map_err(|_| WaddleSendMessageOutcome::NotConnected)?
        .map_err(|err| send_failure_outcome(&err))
}

pub(crate) fn send_failure_outcome(error: &ClientError) -> WaddleSendMessageOutcome {
    match error {
        ClientError::Disconnected => WaddleSendMessageOutcome::NotConnected,
        ClientError::StanzaError(_) => WaddleSendMessageOutcome::StanzaError,
        ClientError::InvalidTransportScheme { .. }
        | ClientError::MissingWebSocketHost
        | ClientError::WebSocketConnectTimeout { .. }
        | ClientError::TransportClosed
        | ClientError::EmptyTransportFrame
        | ClientError::TransportFrameTooLarge { .. }
        | ClientError::InvalidTransportFrame
        | ClientError::InvalidStreamOpenTo
        | ClientError::InvalidStreamOpenFrom
        | ClientError::UnsupportedStreamVersion { .. }
        | ClientError::UnsupportedWebSocketMessage => WaddleSendMessageOutcome::TransportError,
        _ => WaddleSendMessageOutcome::Error,
    }
}

/// Bound an IQ request's shared-FIFO admission and reply wait. A peer that
/// never replies must not keep callers such as call teardown pending forever.
pub(crate) const IQ_REPLY_DEADLINE_MS: u32 = 30_000;

pub(crate) enum IqReplyWait {
    Reply(Result<Element, ClientError>),
    Disconnected,
    DeadlineExpired,
}

pub(crate) async fn wait_iq_reply_with_deadline<F, D>(round_trip: F, deadline: D) -> IqReplyWait
where
    F: core::future::Future<Output = IqReplyWait>,
    D: core::future::Future<Output = ()>,
{
    use futures::future::{select, Either};
    futures::pin_mut!(round_trip);
    futures::pin_mut!(deadline);
    match select(round_trip, deadline).await {
        Either::Left((outcome, _)) => outcome,
        Either::Right(((), _)) => IqReplyWait::DeadlineExpired,
    }
}

pub(crate) async fn iq_reply_from_oneshot(
    rx: oneshot::Receiver<Result<Element, ClientError>>,
) -> IqReplyWait {
    match rx.await {
        Ok(reply) => IqReplyWait::Reply(reply),
        Err(_) => IqReplyWait::Disconnected,
    }
}

pub(crate) fn sleep_ms(ms: u32) -> (impl core::future::Future<Output = ()>, impl FnOnce()) {
    let timer_id = Rc::new(std::cell::Cell::new(None::<f64>));
    let timer_id_for_set = timer_id.clone();
    let promise = js_sys::Promise::new(&mut move |resolve, _reject| {
        if let Some(set_timeout) = global_timer_fn("setTimeout") {
            if let Ok(id) = set_timeout.call2(
                &js_sys::global(),
                &resolve,
                &JsValue::from_f64(f64::from(ms)),
            ) {
                timer_id_for_set.set(id.as_f64());
            }
        }
    });
    let cancel = move || {
        if let (Some(id), Some(clear_timeout)) = (timer_id.get(), global_timer_fn("clearTimeout")) {
            let _ = clear_timeout.call1(&js_sys::global(), &JsValue::from_f64(id));
        }
    };
    let future = async move {
        let _ = wasm_bindgen_futures::JsFuture::from(promise).await;
    };
    (future, cancel)
}

fn global_timer_fn(name: &str) -> Option<js_sys::Function> {
    use wasm_bindgen::JsCast;
    js_sys::Reflect::get(&js_sys::global(), &JsValue::from_str(name))
        .ok()
        .and_then(|value| value.dyn_into::<js_sys::Function>().ok())
}

pub(crate) async fn send_iq_roundtrip(
    inner: &Rc<RefCell<WaddleClientInner>>,
    stanza: Element,
) -> Result<Result<Element, ClientError>, JsValue> {
    let iq_id = stanza
        .attr("id")
        .and_then(|value| waddle_xmpp_client::request::StanzaId::try_new(value).ok());
    let (responder, rx) = oneshot::channel();
    let queue_inner = inner.clone();
    let round_trip = async move {
        if enqueue_command(&queue_inner, WasmCommand::SendIq { stanza, responder })
            .await
            .is_err()
        {
            return IqReplyWait::Disconnected;
        }
        iq_reply_from_oneshot(rx).await
    };
    let (deadline, cancel_deadline) = sleep_ms(IQ_REPLY_DEADLINE_MS);
    struct DeadlineGuard<F: FnOnce()>(Option<F>);
    impl<F: FnOnce()> Drop for DeadlineGuard<F> {
        fn drop(&mut self) {
            if let Some(cancel) = self.0.take() {
                cancel();
            }
        }
    }
    let _deadline_guard = DeadlineGuard(Some(cancel_deadline));
    let outcome = wait_iq_reply_with_deadline(round_trip, deadline).await;
    drop(_deadline_guard);
    match outcome {
        IqReplyWait::Reply(reply) => Ok(reply),
        IqReplyWait::Disconnected => Err(js_error("client is disconnected")),
        IqReplyWait::DeadlineExpired => {
            if let Some(id) = iq_id {
                let cancel_inner = inner.clone();
                wasm_bindgen_futures::spawn_local(async move {
                    let (responder, _response) = oneshot::channel();
                    let _ = enqueue_command(&cancel_inner, WasmCommand::CancelIq { id, responder })
                        .await;
                });
            }
            Ok(Err(ClientError::IqTimeout {
                timeout: std::time::Duration::from_millis(u64::from(IQ_REPLY_DEADLINE_MS)),
            }))
        }
    }
}

pub(crate) async fn send_iq_command(
    inner: Rc<RefCell<WaddleClientInner>>,
    stanza: Element,
) -> Result<Element, JsValue> {
    send_iq_roundtrip(&inner, stanza)
        .await?
        .map_err(iq_rejection)
}

/// Fields the JS side reads off a rejected IQ promise for an RFC 6120
/// §8.3 stanza error (`stanzaErrorContext` in chat's `client-muc-admin.ts`).
/// Split from [`iq_rejection`] so the mapping is testable on native targets,
/// where `JsValue` construction cannot run.
pub(crate) struct StanzaErrorRejectionFields {
    pub message: String,
    pub condition: String,
    pub error_type: &'static str,
    pub text: Option<String>,
    /// The application-specific condition beside the defined one
    /// (RFC 6120 §8.3.4), such as `<archived/>` or `<last-occurrence/>` in
    /// `urn:waddle:meeting:0`.
    pub application_condition: Option<ApplicationCondition>,
}

pub(crate) fn stanza_error_rejection_fields(
    err: &ClientError,
) -> Option<StanzaErrorRejectionFields> {
    let ClientError::StanzaError(stanza_err) = err else {
        return None;
    };
    Some(StanzaErrorRejectionFields {
        message: err.to_string(),
        condition: stanza_err.condition.clone(),
        error_type: stanza_err.error_type.as_str(),
        text: stanza_err.text.clone(),
        application_condition: stanza_err.application_condition.clone(),
    })
}

/// Reject an IQ promise. Stanza errors become a real JS `Error` (so
/// `String(err)` / console paths keep a readable message) carrying
/// `condition`, `errorType`, and `text` properties for telemetry, and
/// `applicationCondition` with `applicationConditionNamespace` when the
/// server sent an application-specific condition; everything else stays a
/// stringified rejection.
pub(crate) fn iq_rejection(err: ClientError) -> JsValue {
    let Some(fields) = stanza_error_rejection_fields(&err) else {
        return js_error(err.to_string());
    };
    let js_err = js_sys::Error::new(&fields.message);
    set_rejection_property(&js_err, "condition", &fields.condition);
    set_rejection_property(&js_err, "errorType", fields.error_type);
    if let Some(text) = &fields.text {
        set_rejection_property(&js_err, "text", text);
    }
    if let Some(application) = &fields.application_condition {
        set_rejection_property(&js_err, "applicationCondition", &application.name);
        set_rejection_property(
            &js_err,
            "applicationConditionNamespace",
            &application.namespace,
        );
    }
    js_err.into()
}

fn set_rejection_property(target: &js_sys::Error, key: &str, value: &str) {
    // Reflect::set only fails on non-objects; an Error is always an
    // object, so a failure would leave the property absent and the JS
    // side falls back to its condition-less path.
    let _ = js_sys::Reflect::set(
        target.as_ref(),
        &JsValue::from_str(key),
        &JsValue::from_str(value),
    );
}

pub(crate) async fn cancel_iq_command(
    inner: Rc<RefCell<WaddleClientInner>>,
    id: String,
) -> Result<(), JsValue> {
    let id = waddle_xmpp_client::request::StanzaId::try_new(id)
        .map_err(|err| js_error(err.to_string()))?;
    let (responder, rx) = oneshot::channel();
    enqueue_command(&inner, WasmCommand::CancelIq { id, responder }).await?;
    rx.await
        .map_err(|_| js_error("client is disconnected"))?
        .map_err(|err| js_error(err.to_string()))
}

pub(crate) async fn request_stream_management_ack_command(
    inner: Rc<RefCell<WaddleClientInner>>,
) -> Result<(), JsValue> {
    let (responder, rx) = oneshot::channel();
    enqueue_command(
        &inner,
        WasmCommand::RequestStreamManagementAck { responder },
    )
    .await?;
    rx.await
        .map_err(|_| js_error("client is disconnected"))?
        .map_err(|err| js_error(err.to_string()))
}

/// Closed synchronous pagehide result exposed to the browser binding. This is
/// deliberately a wasm enum rather than a stringly-typed transport status.
#[wasm_bindgen]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PagehideSmAckEnqueueOutcome {
    Sent,
    AlreadyPending,
    Full,
    Closed,
    Busy,
    WriteFailed,
}

/// Write a typed XEP-0198 `<r/>` through the active driver's exact physical
/// socket before a browser pagehide handler returns. The runtime state is
/// committed only after `WebSocket.send` succeeds.
pub(crate) fn try_request_stream_management_ack_for_pagehide(
    inner: &Rc<RefCell<WaddleClientInner>>,
) -> PagehideSmAckEnqueueOutcome {
    let Ok(inner_ref) = inner.try_borrow() else {
        return PagehideSmAckEnqueueOutcome::Busy;
    };
    let Some(core) = inner_ref.driver_core.clone() else {
        return PagehideSmAckEnqueueOutcome::Closed;
    };
    let Some(command_lane) = inner_ref.command_lane.clone() else {
        return PagehideSmAckEnqueueOutcome::Closed;
    };
    drop(inner_ref);

    let Ok(mut core) = core.try_borrow_mut() else {
        return PagehideSmAckEnqueueOutcome::Busy;
    };
    let Ok(mut command_lane) = command_lane.try_borrow_mut() else {
        return PagehideSmAckEnqueueOutcome::Busy;
    };
    if command_lane.is_closed() {
        return PagehideSmAckEnqueueOutcome::Closed;
    }

    let mut completions = Vec::new();
    while let Some(command) = command_lane.pop_ready() {
        match drain_pagehide_command(inner, &mut core, command, &mut completions) {
            Ok(()) => {}
            Err(()) => {
                // A failed physical write closes the same admission lane the
                // async driver observes. Remaining accepted commands lose
                // their responders as a normal disconnect, never execute
                // after the `<r/>`, and cannot be overtaken on a later turn.
                drop(command_lane.close());
                for completion in completions {
                    command_lane.push_pagehide_completion(completion);
                }
                return PagehideSmAckEnqueueOutcome::WriteFailed;
            }
        }
    }

    if core.runtime.prepare_pagehide_ack() == PagehideAckRequest::AlreadyPending {
        for completion in completions {
            command_lane.push_pagehide_completion(completion);
        }
        return PagehideSmAckEnqueueOutcome::AlreadyPending;
    }

    let message = TransportMessage::Element(SmState::build_request_ack());
    let Ok(frame) = waddle_xmpp_client::encode_message(&message) else {
        for completion in completions {
            command_lane.push_pagehide_completion(completion);
        }
        return PagehideSmAckEnqueueOutcome::WriteFailed;
    };
    if core.web_socket.send_with_str(&frame).is_err() {
        for completion in completions {
            command_lane.push_pagehide_completion(completion);
        }
        return PagehideSmAckEnqueueOutcome::WriteFailed;
    }

    let outcome = if core.runtime.commit_pagehide_ack_written(chrono::Utc::now()) {
        publish_resume_state_snapshot(inner, &core.runtime, core.explicit_disconnect);
        PagehideSmAckEnqueueOutcome::Sent
    } else {
        PagehideSmAckEnqueueOutcome::AlreadyPending
    };
    for completion in completions {
        command_lane.push_pagehide_completion(completion);
    }
    outcome
}

/// Synchronous subset of the regular driver used only while the browser is
/// executing `pagehide`. It performs the physical write and authoritative
/// runtime transition now, then leaves Promise completion/query bookkeeping
/// for the normal driver wakeup. No core borrow survives an await.
fn drain_pagehide_command(
    inner: &Rc<RefCell<WaddleClientInner>>,
    core: &mut WasmDriverCore,
    command: WasmCommand,
    completions: &mut Vec<PagehideCommandCompletion>,
) -> Result<(), ()> {
    match command {
        WasmCommand::SendStanza { stanza, responder } => {
            if !core.runtime.can_send_app_stanza() {
                completions.push(PagehideCommandCompletion::Deferred(
                    DeferredWasmCommand::Stanza { stanza, responder },
                ));
                return Ok(());
            }
            let result = pagehide_send_transport_message(
                inner,
                core,
                TransportMessage::Element(stanza),
                completions,
            );
            let failed = result.is_err();
            completions.push(PagehideCommandCompletion::Stanza { responder, result });
            if failed {
                Err(())
            } else {
                Ok(())
            }
        }
        WasmCommand::SendIq { stanza, responder } => {
            if !core.runtime.can_send_app_stanza() {
                completions.push(PagehideCommandCompletion::Deferred(
                    DeferredWasmCommand::Iq { stanza, responder },
                ));
                return Ok(());
            }
            let result = pagehide_send_transport_message(
                inner,
                core,
                TransportMessage::Element(stanza.clone()),
                completions,
            );
            let failed = result.is_err();
            completions.push(PagehideCommandCompletion::Iq {
                stanza,
                responder,
                result,
            });
            if failed {
                Err(())
            } else {
                Ok(())
            }
        }
        WasmCommand::SendMamQuery {
            stanza,
            query_id,
            responder,
        } => {
            if !core.runtime.can_send_app_stanza() {
                completions.push(PagehideCommandCompletion::Deferred(
                    DeferredWasmCommand::MamQuery {
                        stanza,
                        query_id,
                        responder,
                    },
                ));
                return Ok(());
            }
            let result = pagehide_send_transport_message(
                inner,
                core,
                TransportMessage::Element(stanza.clone()),
                completions,
            );
            let failed = result.is_err();
            completions.push(PagehideCommandCompletion::MamQuery {
                stanza,
                query_id,
                responder,
                result,
            });
            if failed {
                Err(())
            } else {
                Ok(())
            }
        }
        WasmCommand::SendInboxQuery {
            stanza,
            query_id,
            responder,
        } => {
            if !core.runtime.can_send_app_stanza() {
                completions.push(PagehideCommandCompletion::Deferred(
                    DeferredWasmCommand::InboxQuery {
                        stanza,
                        query_id,
                        responder,
                    },
                ));
                return Ok(());
            }
            let result = pagehide_send_transport_message(
                inner,
                core,
                TransportMessage::Element(stanza.clone()),
                completions,
            );
            let failed = result.is_err();
            completions.push(PagehideCommandCompletion::InboxQuery {
                stanza,
                query_id,
                responder,
                result,
            });
            if failed {
                Err(())
            } else {
                Ok(())
            }
        }
        WasmCommand::CancelIq { id, responder } => {
            completions.push(PagehideCommandCompletion::CancelIq { id, responder });
            Ok(())
        }
        WasmCommand::Disconnect { responder } => {
            let result = pagehide_send_transport_message(
                inner,
                core,
                TransportMessage::Close(StreamClose),
                completions,
            );
            let failed = result.is_err();
            if !failed {
                core.explicit_disconnect = true;
                publish_resume_state_snapshot(inner, &core.runtime, true);
            }
            completions.push(PagehideCommandCompletion::Disconnect { responder, result });
            if failed {
                Err(())
            } else {
                Ok(())
            }
        }
        WasmCommand::RequestStreamManagementAck { responder } => {
            let mut result = Ok(());
            for event in core.runtime.request_stream_management_ack() {
                if let ClientEvent::Connection(ConnectionEvent::OutboundMessage(message)) = event {
                    if let Err(err) =
                        pagehide_send_transport_message(inner, core, message, completions)
                    {
                        result = Err(err);
                        break;
                    }
                } else {
                    completions.push(PagehideCommandCompletion::Event(event));
                }
            }
            let failed = result.is_err();
            completions.push(PagehideCommandCompletion::StreamManagementAck { responder, result });
            if failed {
                Err(())
            } else {
                Ok(())
            }
        }
    }
}

fn pagehide_send_transport_message(
    inner: &Rc<RefCell<WaddleClientInner>>,
    core: &mut WasmDriverCore,
    message: TransportMessage,
    completions: &mut Vec<PagehideCommandCompletion>,
) -> DriverResult<()> {
    let frame = waddle_xmpp_client::encode_message(&message)?;
    core.web_socket
        .send_with_str(&frame)
        .map_err(|_| ClientError::TransportClosed)?;
    if matches!(message, TransportMessage::Close(_)) {
        let _ = core.web_socket.close();
    }
    for event in apply_pagehide_message_sent(inner, &mut core.runtime, message)? {
        if let ClientEvent::Connection(ConnectionEvent::OutboundMessage(message)) = event {
            pagehide_send_transport_message(inner, core, message, completions)?;
        } else {
            completions.push(PagehideCommandCompletion::Event(event));
        }
    }
    Ok(())
}

/// Variant of [`send_iq_command`] that surfaces RFC 6120 §8.3 stanza
/// errors as a typed [`waddle_xmpp_client::StanzaError`] on the Rust
/// side instead of rejecting the Promise. Transport / disconnect
/// failures still produce a rejected `JsValue`. Use this when Rust
/// code needs to branch on the stanza error condition (e.g. treat
/// `item-not-found` on a first-publish XEP-0163 PEP fetch as an
/// empty result rather than a hard failure); JS-side consumers can
/// instead read the `condition` property off [`send_iq_command`]'s
/// rejection.
pub(crate) async fn send_iq_command_stanza_aware(
    inner: Rc<RefCell<WaddleClientInner>>,
    stanza: Element,
) -> Result<Result<Element, waddle_xmpp_client::StanzaError>, JsValue> {
    let result = send_iq_roundtrip(&inner, stanza).await?;
    match result {
        Ok(elem) => Ok(Ok(elem)),
        Err(ClientError::StanzaError(stanza_err)) => Ok(Err(stanza_err)),
        Err(other) => Err(js_error(other.to_string())),
    }
}

pub(crate) async fn send_avatar_iq_command(
    inner: Rc<RefCell<WaddleClientInner>>,
    stanza: Element,
) -> Result<Element, AvatarRequestFailure<JsValue>> {
    send_iq_roundtrip(&inner, stanza)
        .await
        .map_err(AvatarRequestFailure::Other)?
        .map_err(|err| match err {
            ClientError::StanzaError(error) => {
                AvatarRequestFailure::from_stanza_error(error, |error| {
                    js_error(ClientError::StanzaError(error).to_string())
                })
            }
            other => AvatarRequestFailure::Other(js_error(other.to_string())),
        })
}

pub(crate) async fn send_mam_query_command(
    inner: Rc<RefCell<WaddleClientInner>>,
    stanza: Element,
    query_id: String,
) -> Result<waddle_xmpp_client::MamPage, JsValue> {
    let (responder, rx) = oneshot::channel();
    enqueue_command(
        &inner,
        WasmCommand::SendMamQuery {
            stanza,
            query_id,
            responder,
        },
    )
    .await?;
    rx.await
        .map_err(|_| js_error("client is disconnected"))?
        .map_err(|err| js_error(err.to_string()))
}

pub(crate) async fn send_inbox_query_command(
    inner: Rc<RefCell<WaddleClientInner>>,
    stanza: Element,
    query_id: String,
) -> Result<InboxPage, JsValue> {
    let (responder, rx) = oneshot::channel();
    enqueue_command(
        &inner,
        WasmCommand::SendInboxQuery {
            stanza,
            query_id,
            responder,
        },
    )
    .await?;
    rx.await
        .map_err(|_| js_error("client is disconnected"))?
        .map_err(|err| js_error(err.to_string()))
}

pub(crate) async fn disconnect_client(
    inner: Rc<RefCell<WaddleClientInner>>,
) -> Result<(), JsValue> {
    let connected = match inner.borrow().command_lane.clone() {
        Some(lane) if !lane.borrow().is_closed() => true,
        None => return Ok(()),
        Some(_) => return Ok(()),
    };
    debug_assert!(connected);

    let (responder, rx) = oneshot::channel();
    enqueue_command(&inner, WasmCommand::Disconnect { responder }).await?;
    inner.borrow_mut().command_lane = None;
    inner.borrow_mut().resume_state = None;
    rx.await
        .map_err(|_| js_error("client is disconnected"))?
        .map_err(|err| js_error(err.to_string()))
}

/// Enqueue a browser command while preserving the former async-channel
/// backpressure. Commands are only considered admitted once they occupy the
/// shared ready FIFO; pagehide drains that same FIFO synchronously.
pub(crate) async fn enqueue_command(
    inner: &Rc<RefCell<WaddleClientInner>>,
    command: WasmCommand,
) -> Result<(), JsValue> {
    let lane = inner
        .borrow()
        .command_lane
        .clone()
        .ok_or_else(|| js_error("client is not connected"))?;
    let admission = lane
        .borrow_mut()
        .enqueue(command)
        .map_err(|_| js_error("client is disconnected"))?;
    if let Some(admission) = admission {
        admission
            .await
            .map_err(|_| js_error("client is disconnected"))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use waddle_xmpp_client::error::{StanzaError, StanzaErrorType};

    fn stanza_error(
        error_type: StanzaErrorType,
        condition: &str,
        text: Option<&str>,
    ) -> ClientError {
        ClientError::StanzaError(StanzaError {
            error_type,
            condition: condition.to_string(),
            text: text.map(str::to_string),
            application_condition: None,
        })
    }

    #[test]
    fn stanza_error_rejection_fields_carry_condition_type_and_text() {
        let err = stanza_error(
            StanzaErrorType::Cancel,
            "item-not-found",
            Some("no such room"),
        );
        let fields = stanza_error_rejection_fields(&err).expect("stanza errors yield fields");
        assert_eq!(fields.condition, "item-not-found");
        assert_eq!(fields.error_type, "cancel");
        assert_eq!(fields.text.as_deref(), Some("no such room"));
        assert_eq!(fields.message, err.to_string());
    }

    #[test]
    fn stanza_error_rejection_fields_carry_the_application_condition() {
        let application = ApplicationCondition {
            namespace: waddle_xmpp_core::meeting::NS_MEETING.to_string(),
            name: waddle_xmpp_core::meeting::LAST_OCCURRENCE.to_string(),
        };
        let err = ClientError::StanzaError(StanzaError {
            error_type: StanzaErrorType::Modify,
            condition: "not-acceptable".to_string(),
            text: None,
            application_condition: Some(application.clone()),
        });
        let fields = stanza_error_rejection_fields(&err).expect("stanza errors yield fields");
        assert_eq!(fields.condition, "not-acceptable");
        assert_eq!(fields.application_condition, Some(application));

        let plain = stanza_error(StanzaErrorType::Auth, "forbidden", None);
        let fields = stanza_error_rejection_fields(&plain).expect("stanza errors yield fields");
        assert_eq!(fields.application_condition, None);
    }

    #[test]
    fn stanza_error_rejection_fields_omit_absent_text() {
        let err = stanza_error(StanzaErrorType::Auth, "forbidden", None);
        let fields = stanza_error_rejection_fields(&err).expect("stanza errors yield fields");
        assert_eq!(fields.condition, "forbidden");
        assert_eq!(fields.error_type, "auth");
        assert_eq!(fields.text, None);
    }

    #[test]
    fn unrecognised_error_type_labels_as_unknown() {
        let err = stanza_error(StanzaErrorType::Unknown, "service-unavailable", None);
        let fields = stanza_error_rejection_fields(&err).expect("stanza errors yield fields");
        assert_eq!(fields.error_type, "unknown");
    }

    #[test]
    fn non_stanza_errors_yield_no_fields() {
        assert!(stanza_error_rejection_fields(&ClientError::Disconnected).is_none());
    }

    fn iq_result_element() -> Element {
        Element::builder("iq", "jabber:client")
            .attr(minidom::rxml::xml_ncname!("type").to_owned(), "result")
            .build()
    }

    #[test]
    fn iq_reply_wait_delivers_reply_when_it_beats_the_deadline() {
        let (tx, rx) = oneshot::channel();
        tx.send(Ok(iq_result_element()))
            .unwrap_or_else(|_| panic!("receiver alive"));
        let outcome = futures::executor::block_on(wait_iq_reply_with_deadline(
            iq_reply_from_oneshot(rx),
            futures::future::pending::<()>(),
        ));
        assert!(matches!(outcome, IqReplyWait::Reply(Ok(_))));
    }

    #[test]
    fn iq_reply_wait_reports_disconnect_when_responder_is_dropped() {
        let (tx, rx) = oneshot::channel::<Result<Element, ClientError>>();
        drop(tx);
        let outcome = futures::executor::block_on(wait_iq_reply_with_deadline(
            iq_reply_from_oneshot(rx),
            futures::future::pending::<()>(),
        ));
        assert!(matches!(outcome, IqReplyWait::Disconnected));
    }

    #[test]
    fn iq_reply_wait_expires_even_when_queue_admission_stalls() {
        let outcome = futures::executor::block_on(wait_iq_reply_with_deadline(
            futures::future::pending::<IqReplyWait>(),
            futures::future::ready(()),
        ));
        assert!(matches!(outcome, IqReplyWait::DeadlineExpired));
    }
}
