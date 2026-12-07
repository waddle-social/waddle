//! Chunked XEP-0198-aware batch writer (issue #1089).
//!
//! Writing a large response batch used to record every countable
//! frame into the 1000-cap unacked queue before anything reached the
//! socket, emit one coalesced `<r/>` after the whole batch, and give
//! inbound `<a/>` acks no chance to drain the queue mid-batch. A MAM
//! history sync or fan-out burst pinned the queue at capacity and
//! evicted one stanza per subsequent send — permanently breaking
//! `<resume/>` for the stream.
//!
//! This writer records and writes frame by frame and follows every
//! `ack_threshold`th countable stanza with an `<r/>` (XEP-0198 §4
//! permits requesting acks at any time).

use super::frame::ResponseFrame;
use super::send::{
    send_ws_message_with_authority, send_ws_message_with_binding, send_ws_protected_space_reply,
    AuthoritySendOutcome, ProtectedSpaceSocketReply, StartProtectedSpaceReply,
};
use super::state::WsConnState;
use super::stream_management::{
    apply_sm_ack_with_fence, is_countable_stanza, CustodyFrame, CustodyPayload, CustodyRefusal,
    LiveCustody,
};
use super::{
    debug, error, info, warn, Message, Sink, SmStanza, StreamExt, WebSocketState, MAX_FRAME_SIZE,
};
use crate::node_lifecycle::NodeAdmissionPermit;
use futures::FutureExt as _;
use waddle_xmpp::stream_management::{SmAck, SmRequest};
use waddle_xmpp::telemetry::attributes::SmEvictionPath;

/// How the writer records countable frames into XEP-0198 bookkeeping.
///
/// Note there is deliberately NO replay exemption for XEP-0313 MAM
/// result frames (issue #1089 asked for one; adversarial review
/// killed it): the client's `h` counts every stanza it receives, and
/// a frame that is counted but can never be re-delivered by resume
/// replay permanently desyncs `outbound_count` from `h` the moment a
/// written frame is lost in flight — un-ackable queue entries and
/// duplicate replays forever after. Recording MAM results like any
/// other stanza keeps the counters convergent; a replayed result is
/// protocol-harmless (XEP-0313 §6.1: clients MUST ignore results they
/// did not request), and queue pressure from archive floods is solved
/// by this writer's chunking + mid-batch ack draining instead.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum BatchSmPolicy {
    /// Record every countable frame into the unacked replay queue.
    Record,
    /// Original receipt time carried by a relayed delivery, without ledger authority.
    RecordAt(chrono::DateTime<chrono::Utc>),
    /// Record nothing. Only for SM resume replay batches, whose
    /// stanzas already sit in the restored unacked queue with their
    /// original sequence numbers.
    ReplaySuppressed,
}

impl BatchSmPolicy {
    /// The receipt time a frame recorded under this policy carries.
    fn receipt_at(self) -> chrono::DateTime<chrono::Utc> {
        match self {
            Self::RecordAt(received_at) => received_at,
            Self::Record | Self::ReplaySuppressed => chrono::Utc::now(),
        }
    }
}

/// Outcome of writing a response batch.
#[must_use = "a closed transport must break the connection loop"]
pub(super) enum BatchWriteOutcome {
    /// Every frame was written; the connection loop continues.
    Continue,
    /// The transport went away mid-batch (send failure). The caller
    /// must break the connection loop; the SM unacked queue already
    /// holds every replayable countable frame of the batch.
    TransportClosed,
    /// The paused send window exhausted its reserved inbound headroom before
    /// receiving a recovering ack. The connection must close through the
    /// non-resumable promotion path without recording the unwritten tail.
    DeferredCapExhausted,
    /// The node serving generation changed before the next record/write.
    AuthorityRevoked,
}

pub(super) struct BatchWriteReport {
    pub(super) outcome: BatchWriteOutcome,
    pub(super) accepted_frame_indices: Vec<usize>,
    /// Frames of this batch that were actually written to the transport
    /// (a prefix of the batch: frame 0 first). Distinct from
    /// `accepted_frame_indices`, which tracks frames recorded/retained for
    /// XEP-0198 replay whether or not they reached the wire.
    pub(super) written_frame_count: usize,
    /// Frames durably accepted by the authoritative XEP-0198 session.
    pub(super) durable_custody_count: usize,
}

/// Normal upper bound on frames the mid-batch drain may park in
/// [`WsConnState::deferred_inbound`]. Once reached the drain stops
/// reading, so a flooding client hits TCP backpressure again instead
/// of converting its send rate into unbounded server heap.
const DEFERRED_INBOUND_CAP: usize = 64;

/// Frames reserved for a paused send window to read through ordinary client
/// traffic while looking for the `<a/>` that reopens it. Normal mid-batch
/// draining never consumes this capacity, so a pause entered near a full
/// deferred queue still gets a bounded chance to recover.
const RESERVED_ACK_HEADROOM: usize = 8;
const NORMAL_DEFERRED_INBOUND_CAP: usize = DEFERRED_INBOUND_CAP - RESERVED_ACK_HEADROOM;

/// Hard limit for deferred inbound frames while a paced batch is waiting for
/// XEP-0198 acknowledgement recovery. This bounds retained payload bytes to
/// [`DEFERRED_INBOUND_ABSOLUTE_CEILING`] times [`MAX_FRAME_SIZE`] (96 MiB at
/// the current 1 MiB frame limit), plus container overhead. Healthy
/// low-chatter clients acknowledge promptly without parking ordinary frames,
/// so their pauses stay well below this last-resort ceiling.
const DEFERRED_INBOUND_ABSOLUTE_CEILING: usize = DEFERRED_INBOUND_CAP + 4 * RESERVED_ACK_HEADROOM;

/// Deadline for a single XEP-0198 send-window pause (issue #1219). A
/// healthy client acks within one RTT; a pause that outlives this means
/// the peer stopped reading. The connection then records the batch tail
/// (capped at queue capacity) and closes into the normal
/// detach-for-resume path — a clean resume beats a poisoned one. Chosen
/// well under the 60 s `SEND_STALL_TIMEOUT` so a stalled pace is
/// resolved long before the send stall would fire.
const SEND_WINDOW_PAUSE_DEADLINE: std::time::Duration = std::time::Duration::from_secs(15);

/// Why a send-window pause loop returned (issue #1219).
enum SendWindowOutcome {
    /// The client acked enough that the window fell to the low watermark;
    /// resume writing.
    Recovered,
    /// Even the paused window's reserved inbound headroom filled before an
    /// ack arrived. The batch must stop without recording its unwritten tail:
    /// cleanup promotes the already-recorded queue and invalidates resume.
    DeferredCapExhausted,
    /// No recovering ack arrived before the deadline — the peer is dead or
    /// stalled. Caller records the tail (capped) and closes for resume.
    TimedOut,
    /// The transport went away while paused.
    TransportClosed,
    AuthorityRevoked,
}

fn batch_authoritative(
    authority: Option<(&NodeAdmissionPermit, &tokio_util::sync::CancellationToken)>,
) -> bool {
    authority
        .is_none_or(|(permit, shutdown)| !shutdown.is_cancelled() && permit.revalidate().is_ok())
}

async fn batch_authority_revoked(
    authority: Option<(&NodeAdmissionPermit, &tokio_util::sync::CancellationToken)>,
) {
    let Some((permit, shutdown)) = authority else {
        std::future::pending::<()>().await;
        return;
    };
    tokio::select! {
        biased;
        _ = shutdown.cancelled() => {}
        _ = permit.revoked() => {}
    }
}

async fn send_window_message<S, E>(
    sender: &mut S,
    message: Message,
    failure_message: &'static str,
    authority: Option<(&NodeAdmissionPermit, &tokio_util::sync::CancellationToken)>,
) -> Result<(), SendWindowOutcome>
where
    S: Sink<Message, Error = E> + Unpin,
    E: super::send::WebSocketWriteError,
{
    match send_ws_message_with_authority(sender, message, failure_message, authority).await {
        AuthoritySendOutcome::Sent => Ok(()),
        AuthoritySendOutcome::TransportClosed => Err(SendWindowOutcome::TransportClosed),
        AuthoritySendOutcome::AuthorityRevoked => Err(SendWindowOutcome::AuthorityRevoked),
    }
}

#[derive(Clone, Copy)]
pub(super) struct BatchAuthority<'a> {
    pub(super) permit: &'a NodeAdmissionPermit,
    pub(super) shutdown: &'a tokio_util::sync::CancellationToken,
}

pub(super) struct BatchSink<'a, S, SE> {
    pub(super) sender: &'a mut S,
    pub(super) protected_start: Option<StartProtectedSpaceReply<S, SE>>,
}

pub(super) async fn write_response_batch_with_admission<S, SE, R, RE, F>(
    sender: &mut S,
    reader: &mut R,
    state: &WebSocketState,
    conn: &mut WsConnState,
    frames: Vec<F>,
    policy: BatchSmPolicy,
    authority: BatchAuthority<'_>,
) -> BatchWriteOutcome
where
    S: Sink<Message, Error = SE> + Unpin,
    SE: super::send::WebSocketWriteError,
    R: futures::Stream<Item = Result<Message, RE>> + Unpin + super::connection::SettleInbound,
    RE: std::fmt::Display,
    F: Into<ResponseFrame>,
{
    write_response_batch_report_with_admission(
        sender, reader, state, conn, frames, policy, authority,
    )
    .await
    .outcome
}

/// Settle each receipt carrier as soon as its ordered response prefix reaches the wire.
#[cfg(test)]
pub(super) async fn write_ingress_response_batch_with_admission<S, SE, R, RE>(
    sender: &mut S,
    reader: &mut R,
    state: &WebSocketState,
    conn: &mut WsConnState,
    responses: &mut super::frame::ResponseBatch,
    policy: BatchSmPolicy,
    authority: BatchAuthority<'_>,
) -> BatchWriteReport
where
    S: Sink<Message, Error = SE> + Unpin,
    SE: super::send::WebSocketWriteError,
    R: futures::Stream<Item = Result<Message, RE>> + Unpin + super::connection::SettleInbound,
    RE: std::fmt::Display,
{
    write_ingress_response_batch_with_protected_sink(
        BatchSink {
            sender,
            protected_start: None,
        },
        reader,
        state,
        conn,
        responses,
        policy,
        authority,
    )
    .await
}

pub(super) async fn write_ingress_response_batch_with_protected_sink<S, SE, R, RE>(
    sink: BatchSink<'_, S, SE>,
    reader: &mut R,
    state: &WebSocketState,
    conn: &mut WsConnState,
    responses: &mut super::frame::ResponseBatch,
    policy: BatchSmPolicy,
    authority: BatchAuthority<'_>,
) -> BatchWriteReport
where
    S: Sink<Message, Error = SE> + Unpin,
    SE: super::send::WebSocketWriteError,
    R: futures::Stream<Item = Result<Message, RE>> + Unpin + super::connection::SettleInbound,
    RE: std::fmt::Display,
{
    let report = write_response_batch_impl(
        sink,
        reader,
        state,
        conn,
        responses.frames.clone(),
        policy,
        Some((authority.permit, authority.shutdown)),
    )
    .await;
    if matches!(report.outcome, BatchWriteOutcome::Continue) {
        let ingress = conn.ingress(state);
        for ingress_report in &mut responses.ingress_reports {
            if let Err(error) = ingress.complete_frame_obligations(ingress_report).await {
                warn!(%error, "Failed to receipt written ingress response frames");
            }
        }
    }
    report
}

/// Retain completion proofs carried through XEP-0198 recovery. Persistence
/// retries run independently of this socket; success means the authority now
/// owns the proofs, so the replay entry can be dropped.
pub(super) async fn complete_replayed_ingress_receipts(
    ingress: &std::sync::Arc<crate::ingress::IngressAuthority>,
    receipts: &[waddle_xmpp::stream_management::SmIngressFrameReceipt],
) -> bool {
    ingress.retry_frame_receipts(receipts).await
}

pub(super) async fn write_response_batch_report_with_admission<S, SE, R, RE, F>(
    sender: &mut S,
    reader: &mut R,
    state: &WebSocketState,
    conn: &mut WsConnState,
    frames: Vec<F>,
    policy: BatchSmPolicy,
    authority: BatchAuthority<'_>,
) -> BatchWriteReport
where
    S: Sink<Message, Error = SE> + Unpin,
    SE: super::send::WebSocketWriteError,
    R: futures::Stream<Item = Result<Message, RE>> + Unpin + super::connection::SettleInbound,
    RE: std::fmt::Display,
    F: Into<ResponseFrame>,
{
    write_response_batch_impl(
        BatchSink {
            sender,
            protected_start: None,
        },
        reader,
        state,
        conn,
        frames.into_iter().map(Into::into).collect(),
        policy,
        Some((authority.permit, authority.shutdown)),
    )
    .await
}

async fn write_response_batch_impl<S, SE, R, RE>(
    sink: BatchSink<'_, S, SE>,
    reader: &mut R,
    state: &WebSocketState,
    conn: &mut WsConnState,
    frames: Vec<ResponseFrame>,
    policy: BatchSmPolicy,
    authority: Option<(&NodeAdmissionPermit, &tokio_util::sync::CancellationToken)>,
) -> BatchWriteReport
where
    S: Sink<Message, Error = SE> + Unpin,
    SE: super::send::WebSocketWriteError,
    R: futures::Stream<Item = Result<Message, RE>> + Unpin + super::connection::SettleInbound,
    RE: std::fmt::Display,
{
    let BatchSink {
        sender,
        protected_start,
    } = sink;
    let total_frames = frames.len();
    let mut accepted_frame_indices = Vec::new();
    let mut written_frame_count = 0usize;
    let mut durable_custody_count = 0usize;
    complete_replayed_ingress_receipts(&conn.ingress(state), &[]).await;
    let mut frames = frames.into_iter().enumerate();
    if !batch_authoritative(authority) {
        accepted_frame_indices.extend(record_remaining_for_replay_indexed(conn, frames, policy));
        return BatchWriteReport {
            outcome: BatchWriteOutcome::AuthorityRevoked,
            accepted_frame_indices,
            written_frame_count,
            durable_custody_count,
        };
    }
    // Send-window pacing applies ONLY before frames that would actually grow
    // the SM unacked queue (issue #1219 review). `ReplaySuppressed` resume
    // replay still never pauses because its frames are already queued, and a
    // `Record` batch whose next frame is uncountable control traffic must
    // write that control through even while a previously-recorded backlog has
    // the pause latch set.
    while let Some((frame_index, frame)) = frames.next() {
        if !batch_authoritative(authority) {
            accepted_frame_indices.extend(record_current_and_remaining_for_replay_indexed(
                conn,
                frame_index,
                frame,
                frames,
                policy,
                false,
            ));
            return BatchWriteReport {
                outcome: BatchWriteOutcome::AuthorityRevoked,
                accepted_frame_indices,
                written_frame_count,
                durable_custody_count,
            };
        }
        // The response is tagged where SM enable succeeds, after enrollment
        // has completed. Never race or cancel the claim/enrollment transaction.
        let binding_permit = if frame.requires_local_binding() {
            let captured = conn
                .phase
                .bound_jid()
                .zip(conn.registry_owner.as_ref())
                .zip(conn.binding_ref.as_ref())
                .and_then(|((jid, owner), binding)| {
                    state
                        .deps
                        .protocol
                        .connection_registry
                        .local_sm_enable_binding_permit_if_owner(
                            jid,
                            owner,
                            binding,
                            &conn.live_resume_control,
                        )
                })
                .filter(|permit| &conn.connection_ref == permit.connection());
            let Some(permit) = captured else {
                return BatchWriteReport {
                    outcome: BatchWriteOutcome::TransportClosed,
                    accepted_frame_indices,
                    written_frame_count,
                    durable_custody_count,
                };
            };
            Some(permit)
        } else {
            None
        };
        let protected = frame.protected_space_reply();
        let frame_xml = protected.map_or_else(
            || frame.clone().into_serialized_xml(),
            |reply| reply.payload.wire().to_owned(),
        );
        let current_should_record = should_record(conn, &frame_xml, policy);
        if current_should_record && conn.sm_state.needs_send_pause() {
            match await_send_window_recovery(sender, reader, state, conn, authority).await {
                SendWindowOutcome::Recovered => {}
                SendWindowOutcome::DeferredCapExhausted => {
                    conn.begin_terminal_sm_recovery();
                    // The client's inbound `h` already advanced for the
                    // stanzas these responses answer (frame.rs handles before
                    // this writer runs), so the current frame and the batch
                    // tail are accepted work: record them into the terminal
                    // recovery inventory instead of dropping them — cleanup
                    // promotes them alongside the recorded prefix.
                    accepted_frame_indices.extend(record_current_and_remaining_for_replay_indexed(
                        conn,
                        frame_index,
                        frame,
                        frames,
                        policy,
                        false,
                    ));
                    return BatchWriteReport {
                        outcome: BatchWriteOutcome::DeferredCapExhausted,
                        accepted_frame_indices,
                        written_frame_count,
                        durable_custody_count,
                    };
                }
                SendWindowOutcome::TransportClosed | SendWindowOutcome::TimedOut => {
                    accepted_frame_indices.extend(record_current_and_remaining_for_replay_indexed(
                        conn,
                        frame_index,
                        frame,
                        frames,
                        policy,
                        false,
                    ));
                    return BatchWriteReport {
                        outcome: BatchWriteOutcome::TransportClosed,
                        accepted_frame_indices,
                        written_frame_count,
                        durable_custody_count,
                    };
                }
                SendWindowOutcome::AuthorityRevoked => {
                    accepted_frame_indices.extend(record_current_and_remaining_for_replay_indexed(
                        conn,
                        frame_index,
                        frame,
                        frames,
                        policy,
                        false,
                    ));
                    return BatchWriteReport {
                        outcome: BatchWriteOutcome::AuthorityRevoked,
                        accepted_frame_indices,
                        written_frame_count,
                        durable_custody_count,
                    };
                }
            }
        }
        let current_was_recorded = current_should_record;
        let request_ack = if current_was_recorded {
            // A durable session takes custody of the frame before the
            // connection's queue or the transport may hold it.
            let provenance = frame.provenance();
            let deletion_hold =
                if let Some(grant) = protected.and_then(|reply| reply.initial_deletion()) {
                    let Some(hold) = grant.hold_delivery(false).await else {
                        continue;
                    };
                    if grant.admit(|| ()).is_none() {
                        continue;
                    }
                    Some(hold)
                } else {
                    None
                };
            let custody = conn
                .durable_sm
                .take_live_custody(
                    &conn.sm_state,
                    CustodyFrame {
                        payload: protected.map_or(CustodyPayload::Wire(&frame_xml), |reply| {
                            CustodyPayload::Protected(&reply.payload)
                        }),
                        original_receipt_at: policy.receipt_at(),
                        provenance: &provenance,
                        ingress_receipts: frame.ingress_receipts(),
                    },
                )
                .await;
            drop(deletion_hold);
            let committed_sequence = match custody {
                LiveCustody::Unmanaged => None,
                LiveCustody::Exposed { sequence } => {
                    durable_custody_count += 1;
                    Some(sequence)
                }
                LiveCustody::Retained => {
                    durable_custody_count += 1;
                    // The authority holds the frame; a resume in progress
                    // writes it after its replay.
                    accepted_frame_indices.push(frame_index);
                    continue;
                }
                LiveCustody::Refused(refusal) => {
                    // The frame is in no custody and is not written. Unless
                    // another generation owns the session, the rest of the
                    // batch is kept for the admission that precedes detach.
                    if refusal != CustodyRefusal::Superseded {
                        accepted_frame_indices.extend(
                            record_current_and_remaining_for_replay_indexed(
                                conn,
                                frame_index,
                                frame,
                                frames,
                                policy,
                                false,
                            ),
                        );
                    }
                    return BatchWriteReport {
                        outcome: BatchWriteOutcome::TransportClosed,
                        accepted_frame_indices,
                        written_frame_count,
                        durable_custody_count,
                    };
                }
            };
            let (request_ack, accepted) = record_live_sm_frame(
                conn,
                protected.map_or_else(
                    || frame_xml.clone(),
                    |reply| reply.payload.to_storage().into_owned(),
                ),
                SmEvictionPath::Batch,
                policy,
                provenance,
                committed_sequence,
            );
            if accepted {
                // Only an entry inside the replay window can carry the
                // obligation forward; a gapped queue cannot prove redelivery.
                conn.sm_state
                    .attach_ingress_receipts(frame.ingress_receipts().to_vec());
                accepted_frame_indices.push(frame_index);
            }
            request_ack
        } else {
            false
        };
        if !batch_authoritative(authority) {
            accepted_frame_indices.extend(record_current_and_remaining_for_replay_indexed(
                conn,
                frame_index,
                frame,
                frames,
                policy,
                current_was_recorded,
            ));
            return BatchWriteReport {
                outcome: BatchWriteOutcome::AuthorityRevoked,
                accepted_frame_indices,
                written_frame_count,
                durable_custody_count,
            };
        }
        // Only the final carrier bears the ordered prefix's obligations. Settle
        // immediately after its write, before ACK cadence can drain or close.
        let replayed_receipts = frame.ingress_receipts().to_vec();
        #[cfg(feature = "test-support")]
        if let (Some(binding), Some(commit)) = (
            binding_permit.as_ref(),
            conn.pending_sm_enable_commit.as_ref(),
        ) {
            if matches!(
                super::characterization_seams::hold_sm_enable_before_start(
                    conn.phase.bound_jid(),
                    commit.stream_id(),
                    binding,
                )
                .await,
                super::characterization_seams::SmEnableHoldOutcome::Refused,
            ) {
                return BatchWriteReport {
                    outcome: BatchWriteOutcome::TransportClosed,
                    accepted_frame_indices,
                    written_frame_count,
                    durable_custody_count,
                };
            }
        }
        let send_outcome = if let Some(reply) = protected {
            match (protected_start, conn.phase.bound_jid()) {
                (Some(start), Some(requester)) => {
                    match send_ws_protected_space_reply(
                        sender,
                        ProtectedSpaceSocketReply {
                            connection: conn.connection_ref.clone(),
                            requester: requester.clone(),
                            payload: reply.payload.clone(),
                            grant: reply.grant.clone(),
                        },
                        start,
                        authority,
                    )
                    .await
                    {
                        AuthoritySendOutcome::Sent => Ok(()),
                        AuthoritySendOutcome::TransportClosed => {
                            Err(SendWindowOutcome::TransportClosed)
                        }
                        AuthoritySendOutcome::AuthorityRevoked => {
                            Err(SendWindowOutcome::AuthorityRevoked)
                        }
                    }
                }
                _ => Err(SendWindowOutcome::TransportClosed),
            }
        } else if let Some(binding) = binding_permit.as_ref() {
            match send_ws_message_with_binding(
                sender,
                Message::Text(frame_xml.into()),
                "Failed to send WebSocket message",
                authority,
                Some((binding, &conn.live_resume_control)),
            )
            .await
            {
                AuthoritySendOutcome::Sent => Ok(()),
                AuthoritySendOutcome::TransportClosed => Err(SendWindowOutcome::TransportClosed),
                AuthoritySendOutcome::AuthorityRevoked => Err(SendWindowOutcome::AuthorityRevoked),
            }
        } else {
            send_window_message(
                sender,
                Message::Text(frame_xml.into()),
                "Failed to send WebSocket message",
                authority,
            )
            .await
        };
        if let Err(outcome) = send_outcome {
            return match outcome {
                SendWindowOutcome::TransportClosed => {
                    accepted_frame_indices
                        .extend(record_remaining_for_replay_indexed(conn, frames, policy));
                    BatchWriteReport {
                        outcome: BatchWriteOutcome::TransportClosed,
                        accepted_frame_indices,
                        written_frame_count,
                        durable_custody_count,
                    }
                }
                SendWindowOutcome::AuthorityRevoked => {
                    // The countable current frame was recorded before the
                    // readiness race; an uncountable control is intentionally
                    // excluded from XEP-0198 replay. Preserve only the tail.
                    accepted_frame_indices
                        .extend(record_remaining_for_replay_indexed(conn, frames, policy));
                    BatchWriteReport {
                        outcome: BatchWriteOutcome::AuthorityRevoked,
                        accepted_frame_indices,
                        written_frame_count,
                        durable_custody_count,
                    }
                }
                SendWindowOutcome::Recovered
                | SendWindowOutcome::DeferredCapExhausted
                | SendWindowOutcome::TimedOut => unreachable!("send outcome only"),
            };
        }
        written_frame_count += 1;
        complete_replayed_ingress_receipts(&conn.ingress(state), &replayed_receipts).await;
        if request_ack {
            if !batch_authoritative(authority) {
                accepted_frame_indices
                    .extend(record_remaining_for_replay_indexed(conn, frames, policy));
                return BatchWriteReport {
                    outcome: BatchWriteOutcome::AuthorityRevoked,
                    accepted_frame_indices,
                    written_frame_count,
                    durable_custody_count,
                };
            }
            if let Err(outcome) = send_window_message(
                sender,
                Message::Text(SmRequest::to_xml().into()),
                "Failed to send SM <r/> request",
                authority,
            )
            .await
            {
                return match outcome {
                    SendWindowOutcome::TransportClosed => {
                        accepted_frame_indices
                            .extend(record_remaining_for_replay_indexed(conn, frames, policy));
                        BatchWriteReport {
                            outcome: BatchWriteOutcome::TransportClosed,
                            accepted_frame_indices,
                            written_frame_count,
                            durable_custody_count,
                        }
                    }
                    SendWindowOutcome::AuthorityRevoked => {
                        accepted_frame_indices
                            .extend(record_remaining_for_replay_indexed(conn, frames, policy));
                        BatchWriteReport {
                            outcome: BatchWriteOutcome::AuthorityRevoked,
                            accepted_frame_indices,
                            written_frame_count,
                            durable_custody_count,
                        }
                    }
                    SendWindowOutcome::Recovered
                    | SendWindowOutcome::DeferredCapExhausted
                    | SendWindowOutcome::TimedOut => unreachable!("send outcome only"),
                };
            }
            conn.sm_state.note_ack_request_sent();
            // Give already-arrived inbound frames a chance to land:
            // `<a/>` acks shrink the unacked queue mid-flood instead
            // of waiting for the whole batch to finish.
            match drain_ready_inbound(sender, reader, state, conn, authority).await {
                DrainSignal::Idle => {}
                DrainSignal::TransportClosed => {
                    accepted_frame_indices
                        .extend(record_remaining_for_replay_indexed(conn, frames, policy));
                    return BatchWriteReport {
                        outcome: BatchWriteOutcome::TransportClosed,
                        accepted_frame_indices,
                        written_frame_count,
                        durable_custody_count,
                    };
                }
                DrainSignal::AuthorityRevoked => {
                    accepted_frame_indices
                        .extend(record_remaining_for_replay_indexed(conn, frames, policy));
                    return BatchWriteReport {
                        outcome: BatchWriteOutcome::AuthorityRevoked,
                        accepted_frame_indices,
                        written_frame_count,
                        durable_custody_count,
                    };
                }
            }
        }
    }
    BatchWriteReport {
        outcome: BatchWriteOutcome::Continue,
        accepted_frame_indices: (0..total_frames).collect(),
        written_frame_count,
        durable_custody_count,
    }
}

/// Block until the XEP-0198 send window recovers to the low watermark,
/// applying `<a/>` acks inline and parking every other inbound frame in
/// the deferred buffer (issue #1219). One off-cadence `<r/>` is sent on
/// entry and re-sent after each ack that does not yet recover the window,
/// because the wasm client acks only in response to a request. Bounded by
/// [`SEND_WINDOW_PAUSE_DEADLINE`] and the reserved portion of
/// [`DEFERRED_INBOUND_ABSOLUTE_CEILING`]. Each recovered pause receives a
/// fresh ordinary-frame allowance, but the absolute ceiling prevents a giant
/// single batch from accumulating that allowance indefinitely. Healthy
/// low-chatter clients park few or no ordinary frames before promptly acking,
/// so they never approach the ceiling; other
/// select concerns (shutdown, keepalive) are not serviced while parked, so
/// the deadline is the safety valve.
async fn await_send_window_recovery<S, SE, R, RE>(
    sender: &mut S,
    reader: &mut R,
    state: &WebSocketState,
    conn: &mut WsConnState,
    authority: Option<(&NodeAdmissionPermit, &tokio_util::sync::CancellationToken)>,
) -> SendWindowOutcome
where
    S: Sink<Message, Error = SE> + Unpin,
    SE: super::send::WebSocketWriteError,
    R: futures::Stream<Item = Result<Message, RE>> + Unpin + super::connection::SettleInbound,
    RE: std::fmt::Display,
{
    if conn.write_interruption.is_cancelled() {
        return SendWindowOutcome::TransportClosed;
    }
    if !batch_authoritative(authority) {
        return SendWindowOutcome::AuthorityRevoked;
    }
    waddle_xmpp::telemetry::reliability::increment_sm_send_window_pause();
    let deadline = tokio::time::Instant::now() + SEND_WINDOW_PAUSE_DEADLINE;
    // Each pause earns a fresh bounded ack-search allowance. A previous
    // successful pause may have parked ordinary frames, but it also proved
    // the client completed an ack roundtrip; permanently charging those
    // frames against later pauses would turn a healthy client terminal.
    let deferred_at_pause_entry = conn.deferred_inbound.len();
    let deferred_cap_for_pause = DEFERRED_INBOUND_CAP
        .max(deferred_at_pause_entry.saturating_add(RESERVED_ACK_HEADROOM))
        .min(DEFERRED_INBOUND_ABSOLUTE_CEILING);
    // Elicit an ack immediately — nothing more is being written until the
    // window recovers, so the client must be prompted.
    if let Err(outcome) = send_window_message(
        sender,
        Message::Text(SmRequest::to_xml().into()),
        "Failed to send SM <r/> at send-window pause",
        authority,
    )
    .await
    {
        return outcome;
    }
    conn.sm_state.note_ack_request_sent();
    let live_resume = std::sync::Arc::clone(&conn.live_resume_control);
    loop {
        if conn.write_interruption.is_cancelled() {
            return SendWindowOutcome::TransportClosed;
        }
        if !batch_authoritative(authority) {
            return SendWindowOutcome::AuthorityRevoked;
        }
        if conn.sm_state.send_window_recovered() {
            return SendWindowOutcome::Recovered;
        }
        if let Err(outcome) =
            service_paused_sm_requests_from_deferred(sender, state, conn, authority).await
        {
            return outcome;
        }
        if conn.deferred_inbound.len() >= deferred_cap_for_pause {
            return SendWindowOutcome::DeferredCapExhausted;
        }
        let next = match tokio::select! {
            biased;
            _ = std::future::poll_fn(|cx| live_resume.poll(cx)) => continue,
            _ = conn.write_interruption.cancelled() => {
                return SendWindowOutcome::TransportClosed;
            }
            _ = batch_authority_revoked(authority) => {
                return SendWindowOutcome::AuthorityRevoked;
            }
            result = tokio::time::timeout_at(deadline, reader.next()) => result,
        } {
            Ok(next) => next,
            Err(_) => {
                waddle_xmpp::telemetry::reliability::increment_sm_send_window_pause_timeout();
                warn!(
                    stream_id = conn.sm_state.stream_id.as_deref().unwrap_or("<unset>"),
                    deadline_secs = SEND_WINDOW_PAUSE_DEADLINE.as_secs(),
                    unacked = conn.sm_state.unacked_count(),
                    queue_len = conn.sm_state.queue_len(),
                    "SM send-window pause timed out with no recovering ack; \
                     closing into detach-for-resume"
                );
                return SendWindowOutcome::TimedOut;
            }
        };
        if conn.write_interruption.is_cancelled() {
            return SendWindowOutcome::TransportClosed;
        }
        if !batch_authoritative(authority) {
            return SendWindowOutcome::AuthorityRevoked;
        }
        match next {
            Some(Ok(Message::Text(text))) => {
                conn.note_transport_activity();
                if text.len() > MAX_FRAME_SIZE {
                    warn!(
                        len = text.len(),
                        max = MAX_FRAME_SIZE,
                        "Dropping oversized inbound frame during send-window pause"
                    );
                } else if let Some(h) = parse_sm_ack_h(text.as_str()) {
                    let ingress = conn.ingress(state);
                    let responses = apply_sm_ack_with_fence(
                        state,
                        &ingress,
                        &mut conn.sm_state,
                        &mut conn.phase,
                        h,
                        conn.sm_ingress_fence.as_ref(),
                        &mut conn.durable_sm,
                    )
                    .await;
                    if !batch_authoritative(authority) {
                        return SendWindowOutcome::AuthorityRevoked;
                    }
                    for response in responses {
                        if !batch_authoritative(authority) {
                            return SendWindowOutcome::AuthorityRevoked;
                        }
                        if let Err(outcome) = send_window_message(
                            sender,
                            Message::Text(response.into_serialized_xml().into()),
                            "Failed to send SM ack stream error",
                            authority,
                        )
                        .await
                        {
                            return outcome;
                        }
                    }
                    if conn.phase.is_closing() {
                        return SendWindowOutcome::TransportClosed;
                    }
                    // The ack shrank the window (via acknowledge → the pause
                    // latch clears once it reaches the low watermark). If it
                    // is not recovered yet, re-request so the client keeps
                    // acking — it does not ack unprompted.
                    if !conn.sm_state.send_window_recovered() {
                        if !batch_authoritative(authority) {
                            return SendWindowOutcome::AuthorityRevoked;
                        }
                        if let Err(outcome) = send_window_message(
                            sender,
                            Message::Text(SmRequest::to_xml().into()),
                            "Failed to re-send SM <r/> during send-window pause",
                            authority,
                        )
                        .await
                        {
                            return outcome;
                        }
                        conn.sm_state.note_ack_request_sent();
                    }
                } else if is_client_sm_request(text.as_str()) {
                    if !batch_authoritative(authority) {
                        return SendWindowOutcome::AuthorityRevoked;
                    }
                    let ingress = conn.ingress(state);
                    if super::stream_management::flush_ingress_checkpoint(
                        &ingress,
                        &conn.sm_state,
                        &mut conn.sm_inbound_completion,
                    )
                    .await
                    .is_err()
                    {
                        return SendWindowOutcome::TransportClosed;
                    }
                    if let Err(outcome) = send_window_message(
                        sender,
                        Message::Text(SmAck::new(conn.sm_state.inbound_count()).to_xml().into()),
                        "Failed to answer client SM <r/> during send-window pause",
                        authority,
                    )
                    .await
                    {
                        return outcome;
                    }
                } else {
                    conn.deferred_inbound.push_back(text);
                }
            }
            Some(Ok(Message::Ping(data))) => {
                conn.note_transport_activity();
                if let Err(outcome) = send_window_message(
                    sender,
                    Message::Pong(data),
                    "Failed to send pong",
                    authority,
                )
                .await
                {
                    return outcome;
                }
            }
            Some(Ok(Message::Pong(_))) | Some(Ok(Message::Binary(_))) => {
                conn.note_transport_activity();
            }
            Some(Ok(Message::Close(_))) => {
                info!("WebSocket close requested during send-window pause");
                return SendWindowOutcome::TransportClosed;
            }
            Some(Err(error)) => {
                error!(error = %error, "WebSocket error during send-window pause");
                return SendWindowOutcome::TransportClosed;
            }
            None => {
                debug!("WebSocket stream ended during send-window pause");
                return SendWindowOutcome::TransportClosed;
            }
        }
    }
}

async fn service_paused_sm_requests_from_deferred<S, E>(
    sender: &mut S,
    state: &WebSocketState,
    conn: &mut WsConnState,
    authority: Option<(&NodeAdmissionPermit, &tokio_util::sync::CancellationToken)>,
) -> Result<(), SendWindowOutcome>
where
    S: Sink<Message, Error = E> + Unpin,
    E: super::send::WebSocketWriteError,
{
    // Service every parked SM request, not only one sitting at the queue
    // front: ordinary frames parked ahead of an `<r/>` must not keep it
    // charged against deferred capacity, or a near-full queue terminalizes
    // before the client's recovering `<a/>` can be read. Answering early is
    // sound — `h` counts only stanzas already handled, and the parked
    // ordinary frames ahead of the request are by definition not yet
    // handled.
    while let Some(index) = conn
        .deferred_inbound
        .iter()
        .position(|text| is_client_sm_request(text.as_str()))
    {
        if conn.write_interruption.is_cancelled() {
            return Err(SendWindowOutcome::TransportClosed);
        }
        if !batch_authoritative(authority) {
            return Err(SendWindowOutcome::AuthorityRevoked);
        }
        conn.deferred_inbound.remove(index);
        let ingress = conn.ingress(state);
        super::stream_management::flush_ingress_checkpoint(
            &ingress,
            &conn.sm_state,
            &mut conn.sm_inbound_completion,
        )
        .await
        .map_err(|_| SendWindowOutcome::TransportClosed)?;
        send_window_message(
            sender,
            Message::Text(SmAck::new(conn.sm_state.inbound_count()).to_xml().into()),
            "Failed to answer deferred client SM <r/> during send-window pause",
            authority,
        )
        .await?;
    }
    Ok(())
}

fn should_record(conn: &WsConnState, frame_xml: &str, policy: BatchSmPolicy) -> bool {
    conn.sm_state.enabled
        && matches!(policy, BatchSmPolicy::Record | BatchSmPolicy::RecordAt(_))
        && is_countable_stanza(frame_xml)
}

/// Record a counted frame in the connection's queue. `committed_sequence` is
/// the outbound counter value a durable session committed for it; without
/// one the queue counts the frame itself.
fn record_live_sm_frame(
    conn: &mut WsConnState,
    frame_xml: String,
    eviction_path: SmEvictionPath,
    policy: BatchSmPolicy,
    provenance: waddle_xmpp::stream_management::SmFrameProvenance,
    committed_sequence: Option<u32>,
) -> (bool, bool) {
    let received_at = policy.receipt_at();
    let recorded = match committed_sequence {
        Some(sequence) => conn.sm_state.record_committed_outbound(
            sequence,
            frame_xml,
            received_at,
            eviction_path,
            provenance,
        ),
        None => conn.sm_state.record_outbound_with_provenance(
            frame_xml,
            received_at,
            eviction_path,
            provenance,
        ),
    };
    let request_ack = recorded.request_ack;
    // A replay gap means resume can no longer guarantee recovery of newly
    // recorded-but-unwritten frames. Keep them in recovery inventory, but do
    // not settle producer completions as if they were durably accepted.
    let accepted = conn.sm_state.replay_gap_through().is_none();
    (request_ack, accepted)
}

/// The transport died mid-batch (or a send-window pause timed out): record
/// every not-yet-written countable frame so the resume replay window covers
/// the rest of the batch. The cadence signal is moot (no wire), which mirrors
/// the detach-drain contract in `replay.rs`.
///
/// Also used by the connection loop's shutdown path for responses to
/// frames the drain had deferred before the transport went away.
///
/// Before terminal recovery this records via
/// [`StreamManagementState::record_outbound`], which marks a replay gap if a
/// post-transport-loss tail cannot fit. Once deferred headroom is exhausted,
/// it instead writes exclusively to `terminal_sm_recovery`: terminal cleanup
/// promotes the bounded recorded prefix and rejects resume, so partial
/// recording is acceptable and no later frame can evict the already-recorded
/// prefix from the capped live SM queue.
pub(super) fn record_remaining_for_replay<F>(
    conn: &mut WsConnState,
    frames: impl Iterator<Item = F>,
    policy: BatchSmPolicy,
) -> Vec<usize>
where
    F: Into<ResponseFrame>,
{
    record_remaining_for_replay_indexed(conn, frames.enumerate(), policy)
}

/// Preserve the current frame plus the unconsumed iterator tail when
/// revocation lands before the current frame was locally recorded. Once a
/// countable frame has entered the SM queue, recording it again would create
/// a duplicate sequence entry; only the iterator tail remains to be saved.
fn record_current_and_remaining_for_replay_indexed(
    conn: &mut WsConnState,
    current_index: usize,
    current: ResponseFrame,
    remaining: impl Iterator<Item = (usize, ResponseFrame)>,
    policy: BatchSmPolicy,
    current_already_recorded: bool,
) -> Vec<usize> {
    if current_already_recorded {
        record_remaining_for_replay_indexed(conn, remaining, policy)
    } else {
        record_remaining_for_replay_indexed(
            conn,
            std::iter::once((current_index, current)).chain(remaining),
            policy,
        )
    }
}

fn record_remaining_for_replay_indexed<F>(
    conn: &mut WsConnState,
    frames: impl Iterator<Item = (usize, F)>,
    policy: BatchSmPolicy,
) -> Vec<usize>
where
    F: Into<ResponseFrame>,
{
    let mut accepted_frame_indices = Vec::new();
    for (frame_index, frame) in frames {
        let frame: ResponseFrame = frame.into();
        let ingress_receipts = frame.ingress_receipts().to_vec();
        let provenance = frame.provenance();
        let protected = frame.protected_space_reply();
        if protected.is_some_and(|reply| reply.initial_deletion().is_some()) {
            // An initial deletion can enter SM only through the custody hold.
            continue;
        }
        let frame_xml = protected.map_or_else(
            || frame.clone().into_serialized_xml(),
            |reply| reply.payload.wire().to_owned(),
        );
        if should_record(conn, &frame_xml, policy) {
            let retained =
                protected.map_or(frame_xml, |reply| reply.payload.to_storage().into_owned());
            let accepted = if conn.sm_recovery_required {
                let before = conn.terminal_sm_recovery.queue_len();
                let received_at = match policy {
                    BatchSmPolicy::RecordAt(received_at) => received_at,
                    BatchSmPolicy::Record | BatchSmPolicy::ReplaySuppressed => chrono::Utc::now(),
                };
                conn.record_terminal_recovery_outbound_with_provenance(
                    retained,
                    received_at,
                    provenance,
                );
                let accepted = conn.terminal_sm_recovery.queue_len() > before;
                if accepted {
                    conn.terminal_sm_recovery
                        .attach_ingress_receipts(ingress_receipts);
                }
                accepted
            } else {
                let (_, accepted) = record_live_sm_frame(
                    conn,
                    retained,
                    SmEvictionPath::ReplayTail,
                    policy,
                    provenance,
                    None,
                );
                if accepted {
                    conn.sm_state.attach_ingress_receipts(ingress_receipts);
                }
                accepted
            };
            if accepted {
                accepted_frame_indices.push(frame_index);
            }
        }
    }
    conn.warn_terminal_recovery_drops_once();
    accepted_frame_indices
}

/// Result of a non-blocking inbound drain pass.
enum DrainSignal {
    /// Socket has no more buffered frames right now; keep writing.
    Idle,
    /// Peer closed (WS close frame, stream end, or read error). The
    /// batch must stop and the connection loop must exit.
    TransportClosed,
    AuthorityRevoked,
}

/// Non-blockingly pull already-buffered inbound frames off the
/// socket. `<a/>` acks are applied immediately (they are what keeps
/// the unacked queue from evicting mid-flood); every other text frame
/// is deferred, in arrival order, for the main frame dispatcher — up
/// to [`NORMAL_DEFERRED_INBOUND_CAP`], past which the drain stops reading so
/// TCP backpressure throttles a flooding client. Pings are answered
/// inline so a mid-flood client keepalive isn't starved;
/// pongs/binary only count as liveness evidence.
async fn drain_ready_inbound<S, SE, R, RE>(
    sender: &mut S,
    reader: &mut R,
    state: &WebSocketState,
    conn: &mut WsConnState,
    authority: Option<(&NodeAdmissionPermit, &tokio_util::sync::CancellationToken)>,
) -> DrainSignal
where
    S: Sink<Message, Error = SE> + Unpin,
    SE: super::send::WebSocketWriteError,
    R: futures::Stream<Item = Result<Message, RE>> + Unpin + super::connection::SettleInbound,
    RE: std::fmt::Display,
{
    loop {
        // Inline drains run on the owner task too. Service preflight before
        // consuming another ACK, so a ready Pong/ACK flood cannot starve it.
        std::future::poll_fn(|cx| {
            let _ = conn.live_resume_control.poll(cx);
            std::task::Poll::Ready(())
        })
        .await;
        if conn.write_interruption.is_cancelled() {
            return DrainSignal::TransportClosed;
        }
        if !batch_authoritative(authority) {
            return DrainSignal::AuthorityRevoked;
        }
        if conn.deferred_inbound.len() >= NORMAL_DEFERRED_INBOUND_CAP {
            return DrainSignal::Idle;
        }
        // Take every frame the socket already holds, as a reader polling its
        // own socket would, and not only the one a pump has brought forward.
        reader.settle_inbound().await;
        let Some(next) = reader.next().now_or_never() else {
            // Nothing buffered right now — back to writing.
            return DrainSignal::Idle;
        };
        if conn.write_interruption.is_cancelled() {
            return DrainSignal::TransportClosed;
        }
        match next {
            Some(Ok(Message::Text(text))) => {
                conn.note_transport_activity();
                if text.len() > MAX_FRAME_SIZE {
                    // The main dispatcher's MAX_FRAME_SIZE backstop
                    // would drop this frame anyway; dropping it here
                    // keeps up to 64 near-1MiB frames from being
                    // retained in `deferred_inbound` until the loop
                    // gets around to processing the backlog.
                    warn!(
                        len = text.len(),
                        max = MAX_FRAME_SIZE,
                        "Dropping oversized inbound frame during mid-batch drain"
                    );
                } else if let Some(h) = parse_sm_ack_h(text.as_str()) {
                    // Applied ahead of any frames already parked in
                    // `deferred_inbound`. Safe ONLY because ack
                    // application is order-independent here: `h` is
                    // cumulative/monotone, and `delete_acked_in_window`
                    // removes rows keyed on the newly-acked window
                    // (last_acked, h] — outbound stanzas a deferred
                    // frame produces later get sequences past h and are
                    // untouched. If ack handling ever grows a side
                    // effect that is not keyed on the acked window, it
                    // must move to the deferred queue instead of
                    // running inline.
                    // Issue #1099: a handled-count-too-high `h` makes
                    // apply_sm_ack return the stream error + close
                    // frames and flip the phase to Closing instead of
                    // purging the replay queue. Write them and end the
                    // batch — the connection is terminating.
                    let ingress = conn.ingress(state);
                    let responses = apply_sm_ack_with_fence(
                        state,
                        &ingress,
                        &mut conn.sm_state,
                        &mut conn.phase,
                        h,
                        conn.sm_ingress_fence.as_ref(),
                        &mut conn.durable_sm,
                    )
                    .await;
                    if !batch_authoritative(authority) {
                        return DrainSignal::AuthorityRevoked;
                    }
                    for response in responses {
                        if !batch_authoritative(authority) {
                            return DrainSignal::AuthorityRevoked;
                        }
                        if let Err(outcome) = send_window_message(
                            sender,
                            Message::Text(response.into_serialized_xml().into()),
                            "Failed to send SM ack stream error",
                            authority,
                        )
                        .await
                        {
                            return match outcome {
                                SendWindowOutcome::TransportClosed => DrainSignal::TransportClosed,
                                SendWindowOutcome::AuthorityRevoked => {
                                    DrainSignal::AuthorityRevoked
                                }
                                SendWindowOutcome::Recovered
                                | SendWindowOutcome::DeferredCapExhausted
                                | SendWindowOutcome::TimedOut => unreachable!("send outcome only"),
                            };
                        }
                    }
                    if conn.phase.is_closing() {
                        return DrainSignal::TransportClosed;
                    }
                } else {
                    conn.deferred_inbound.push_back(text);
                }
            }
            Some(Ok(Message::Ping(data))) => {
                conn.note_transport_activity();
                if let Err(outcome) = send_window_message(
                    sender,
                    Message::Pong(data),
                    "Failed to send pong",
                    authority,
                )
                .await
                {
                    return match outcome {
                        SendWindowOutcome::TransportClosed => DrainSignal::TransportClosed,
                        SendWindowOutcome::AuthorityRevoked => DrainSignal::AuthorityRevoked,
                        SendWindowOutcome::Recovered
                        | SendWindowOutcome::DeferredCapExhausted
                        | SendWindowOutcome::TimedOut => unreachable!("send outcome only"),
                    };
                }
            }
            Some(Ok(Message::Pong(_))) | Some(Ok(Message::Binary(_))) => {
                conn.note_transport_activity();
            }
            Some(Ok(Message::Close(_))) => {
                info!("WebSocket close requested during outbound batch");
                return DrainSignal::TransportClosed;
            }
            Some(Err(error)) => {
                error!(error = %error, "WebSocket error during outbound batch drain");
                return DrainSignal::TransportClosed;
            }
            None => {
                debug!("WebSocket stream ended during outbound batch drain");
                return DrainSignal::TransportClosed;
            }
        }
    }
}

/// Parse a frame as an XEP-0198 `<a h='N'/>` nonza, returning `h`.
/// Anything else returns `None` and is left for the main frame
/// dispatcher. Oversized frames never reach this — the drain drops
/// them before parsing, mirroring the dispatcher's `MAX_FRAME_SIZE`
/// backstop.
fn parse_sm_ack_h(frame: &str) -> Option<u32> {
    if !SmStanza::is_client_nonza_candidate(frame) {
        return None;
    }
    match SmStanza::parse(frame) {
        Some(SmStanza::Ack(ack)) => Some(ack.h),
        _ => None,
    }
}

fn is_client_sm_request(frame: &str) -> bool {
    SmStanza::is_client_nonza_candidate(frame)
        && matches!(SmStanza::parse(frame), Some(SmStanza::Request))
}

#[cfg(test)]
#[path = "tests/ingress_replay_receipts.rs"]
mod ingress_replay_receipts;
