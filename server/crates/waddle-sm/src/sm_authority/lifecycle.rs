//! Detach, compensation, owner loss, expiry and terminal custody.

use chrono::{DateTime, Utc};
use jid::FullJid;
use thiserror::Error;
use waddle_xmpp::ownership::{SessionGeneration, SmSessionKey};
use waddle_xmpp::stream_management::durable::{
    transition, DurableSmEvent, DurableSmState, OwnerFence, TransitionError,
};
use waddle_xmpp::stream_management::persistence::{PersistedSession, SmClaimFence};

use super::custody::{load_frames_in_read, OwnerError, OwnerRejection, RetainedFrame};
use super::error::DurableSmError;
use super::record::{self, DurableSessionRecord};
use super::resume::ResumedCommit;
use super::store::{claim_is_held_in_write, DurableSmStore, WriteFailure};
use crate::sm_persistence::durable_rows;
use crate::writer::Settle;
use std::future::Future;
use waddle_db::{DatabaseError, WriteTransaction};

/// The owner's projection of its resource at the moment its transport ends.
#[derive(Debug, Clone)]
pub struct DetachSnapshot {
    /// Presence, carbons, roster and blocklist interest and the occupancy
    /// session. Its stream id, JID, counters and detach time are replaced by
    /// the authority's own values when it is stored.
    pub resource: PersistedSession,
    /// The owner's handled count of client stanzas.
    pub inbound_handled: u64,
}

/// A known outcome of an operation that needs no owner fence.
#[derive(Debug, Error)]
pub enum LifecycleRejection {
    #[error("no such durable SM session")]
    UnknownSession,
    #[error("the session is at generation {stored:?}, not {presented:?}")]
    GenerationMismatch {
        stored: SessionGeneration,
        presented: SessionGeneration,
    },
    #[error(transparent)]
    Transition(#[from] TransitionError),
    #[error("the resume window has not elapsed")]
    NotDue,
    #[error("this node does not hold the session claim it named")]
    ClaimFenceMissing,
    #[error(transparent)]
    Store(#[from] DurableSmError),
}

#[derive(Debug, Error)]
pub enum LifecycleError {
    #[error(transparent)]
    Rejected(#[from] LifecycleRejection),
    /// The commit outcome is unknown. Each lifecycle operation may be
    /// repeated: a transition that already happened is then rejected by the
    /// state machine.
    #[error("the commit outcome is unknown")]
    Indeterminate(#[source] DurableSmError),
}

/// A terminal session and how many frames it still retains.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TerminalSession {
    pub session: SmSessionKey,
    pub full_jid: FullJid,
    pub state: DurableSmState,
    pub retained_frames: u64,
}

impl DurableSmStore {
    /// Move the owner's session to `Detached` and store its resource
    /// snapshot. The first detach time stands: a later detach of a session
    /// that was resumed but never completed does not renew its window.
    pub async fn detach(
        &self,
        fence: &OwnerFence,
        claim: Option<&SmClaimFence>,
        snapshot: DetachSnapshot,
        now: DateTime<Utc>,
    ) -> Result<(), OwnerError> {
        self.write_owned(fence, claim, move |tx, mut stored| {
            stored.state = transition(stored.state, DurableSmEvent::Detach)
                .map_err(|_| OwnerRejection::NotOwned(stored.state))?;
            stored.inbound_handled = stored.inbound_handled.max(snapshot.inbound_handled);
            // The owner states the generation its resource is published under,
            // which also records it for a session enabled before it was stored.
            stored.occupancy_session = Some(snapshot.resource.occupancy_session);
            let detached_at = *stored.detached_at.get_or_insert(now);
            let resource = PersistedSession {
                stream_id: record::stream_id(stored.session),
                jid: stored.full_jid.clone(),
                inbound_count: stored.inbound_handled as u32,
                outbound_count: stored.window.appended().wire(),
                last_acked: stored.window.acked().wire(),
                replay_gap_through: None,
                max_resume_time: Some(
                    u32::try_from(stored.max_resume.as_secs()).unwrap_or(u32::MAX),
                ),
                detached_at,
                max_resume_duration: stored.max_resume,
                ..snapshot.resource
            };
            durable_rows::store_resource_snapshot_in_write(tx, &stored.principal, &resource)
                .map_err(DurableSmError::from)?;
            record::update_in_write(tx, &stored, now)?;
            Ok(Settle::Commit(()))
        })
        .await
    }

    /// Return a resumed session that could not publish its endpoint to
    /// `Detached`. The stored resource snapshot and first detach time are
    /// kept, so the session stays resumable for the rest of its window. A
    /// compensation that names a superseded generation fails its fence and
    /// changes nothing.
    pub async fn compensate_resume(
        &self,
        resumed: &ResumedCommit,
        claim: Option<&SmClaimFence>,
        now: DateTime<Utc>,
    ) -> Result<(), OwnerError> {
        self.write_owned(resumed.fence(), claim, move |tx, mut stored| {
            if stored.state != DurableSmState::TransferHydrating {
                return Err(OwnerRejection::NotOwned(stored.state));
            }
            stored.state = DurableSmState::Detached;
            stored.detached_at.get_or_insert(now);
            record::update_in_write(tx, &stored, now)?;
            Ok(Settle::Commit(()))
        })
        .await
    }

    /// End the owner's session deliberately. Retained frames stay in custody
    /// until [`Self::release_terminal`].
    pub async fn close(
        &self,
        fence: &OwnerFence,
        claim: Option<&SmClaimFence>,
        now: DateTime<Utc>,
    ) -> Result<(), OwnerError> {
        self.write_owned(fence, claim, move |tx, mut stored| {
            stored.state = transition(stored.state, DurableSmEvent::Close)
                .map_err(|_| OwnerRejection::NotOwned(stored.state))?;
            record::update_in_write(tx, &stored, now)?;
            Ok(Settle::Commit(()))
        })
        .await
    }

    /// After a single-node process restart no binding of the previous
    /// process exists, so every owned session is detached. Returns how many
    /// sessions moved.
    pub async fn detach_owners_of_previous_process(
        &self,
        now: DateTime<Utc>,
    ) -> Result<u64, LifecycleError> {
        self.write(move |tx| {
            let moved =
                record::detach_all_owned_in_write(tx, now).map_err(LifecycleRejection::from)?;
            Ok(Settle::Commit(moved))
        })
        .await
    }

    /// Detached sessions whose resume window has elapsed at `now`.
    pub async fn due_for_expiry(
        &self,
        now: DateTime<Utc>,
        limit: u32,
    ) -> Result<Vec<SmSessionKey>, DurableSmError> {
        record::due_for_expiry(&self.db, now, limit).await
    }

    /// Expire one detached session whose window has elapsed. The decision is
    /// made under the row lock, so a resume that committed first wins and
    /// the expiry is rejected.
    pub async fn expire(
        &self,
        session: SmSessionKey,
        claim: Option<&SmClaimFence>,
        now: DateTime<Utc>,
    ) -> Result<TerminalSession, LifecycleError> {
        self.write_unowned(session, claim, move |tx, mut stored| {
            let due = stored.detached_at.is_some_and(|detached_at| {
                now.signed_duration_since(detached_at)
                    .to_std()
                    .is_ok_and(|elapsed| elapsed >= stored.max_resume)
            });
            if stored.state == DurableSmState::Detached && !due {
                return Err(LifecycleRejection::NotDue);
            }
            stored.state = transition(stored.state, DurableSmEvent::Expire)?;
            let terminal = terminal_session(&stored);
            record::update_in_write(tx, &stored, now)?;
            Ok(Settle::Commit(terminal))
        })
        .await
    }

    /// End every session of `resource` that is not already terminal, because
    /// the resource was bound again.
    pub async fn replace_resource_sessions(
        &self,
        resource: &FullJid,
        now: DateTime<Utc>,
    ) -> Result<Vec<TerminalSession>, LifecycleError> {
        let resource = resource.clone();
        self.write(move |tx| {
            let sessions = record::load_resource_for_update_in_write(tx, &resource)
                .map_err(LifecycleRejection::from)?;
            let mut replaced = Vec::new();
            for mut stored in sessions {
                let Ok(state) = transition(stored.state, DurableSmEvent::Replace) else {
                    continue;
                };
                stored.state = state;
                record::update_in_write(tx, &stored, now).map_err(LifecycleRejection::from)?;
                replaced.push(terminal_session(&stored));
            }
            Ok(Settle::Commit(replaced))
        })
        .await
    }

    /// The sessions of `resource` that are not terminal, as read now. A
    /// listed session may change before it is locked; each write reloads it.
    pub async fn resource_sessions(
        &self,
        resource: &FullJid,
    ) -> Result<Vec<DurableSessionRecord>, DurableSmError> {
        let sessions = record::load_resource(&self.db, resource).await?;
        Ok(sessions
            .into_iter()
            .filter(|stored| !stored.state.is_terminal())
            .collect())
    }

    /// End one session because its resource was bound again, under the
    /// session claim `claim` that this node holds. The claim is asserted in
    /// the same transaction, so a session whose claim moved meanwhile is
    /// left to its new holder.
    pub async fn replace_session(
        &self,
        session: SmSessionKey,
        claim: Option<&SmClaimFence>,
        now: DateTime<Utc>,
    ) -> Result<TerminalSession, LifecycleError> {
        self.write_unowned(session, claim, move |tx, mut stored| {
            stored.state = transition(stored.state, DurableSmEvent::Replace)?;
            let terminal = terminal_session(&stored);
            record::update_in_write(tx, &stored, now)?;
            Ok(Settle::Commit(terminal))
        })
        .await
    }

    /// The frames a terminal session still holds in custody, in ordinal
    /// order, for the consumer that transfers them to offline delivery.
    pub async fn terminal_frames(
        &self,
        session: SmSessionKey,
    ) -> Result<Vec<RetainedFrame>, LifecycleError> {
        let mut tx = self
            .db
            .begin_read()
            .await
            .map_err(|error| LifecycleRejection::Store(error.into()))?;
        let stored = record::load_in_read(&mut tx, session)
            .await
            .map_err(LifecycleRejection::from)?
            .ok_or(LifecycleRejection::UnknownSession)?;
        if !stored.state.is_terminal() {
            return Err(
                LifecycleRejection::Transition(TransitionError::NotApplicable {
                    state: stored.state,
                    event: DurableSmEvent::Expire,
                })
                .into(),
            );
        }
        let frames = load_frames_in_read(&mut tx, session, stored.window.replay())
            .await
            .map_err(LifecycleRejection::from)?;
        tx.rollback()
            .await
            .map_err(|error| LifecycleRejection::Store(error.into()))?;
        Ok(frames)
    }

    /// Terminal sessions that still hold custody for the consumer to
    /// transfer and release: retained frames, a resource snapshot or
    /// operation outcomes.
    pub async fn terminal_with_custody(
        &self,
        limit: u32,
    ) -> Result<Vec<SmSessionKey>, DurableSmError> {
        record::terminal_with_custody(&self.db, limit).await
    }

    /// The resource snapshot a terminal session still holds: the state its
    /// last owner stored when it detached. Absent when the session ended
    /// without detaching, or after its custody was released.
    pub async fn terminal_resource(
        &self,
        session: SmSessionKey,
    ) -> Result<Option<PersistedSession>, DurableSmError> {
        Ok(durable_rows::load_resource_snapshot(&self.db, &record::stream_id(session)).await?)
    }

    /// The `sm_sessions` and `sm_unacked` stream id of every session this
    /// authority holds. Another reader of those relations uses it to leave
    /// the authority's rows alone.
    pub async fn stream_ids(
        &self,
    ) -> Result<Vec<waddle_xmpp::pending_delivery::SmSessionId>, DurableSmError> {
        record::all_stream_ids(&self.db).await
    }

    /// Release a terminal session's custody after its frames were
    /// transferred: delete the frames and the resource snapshot and close
    /// the window. The session row remains as a tombstone.
    pub async fn release_terminal(
        &self,
        session: SmSessionKey,
        claim: Option<&SmClaimFence>,
        now: DateTime<Utc>,
    ) -> Result<(), LifecycleError> {
        self.write_unowned(session, claim, move |tx, mut stored| {
            if !stored.state.is_terminal() {
                return Err(LifecycleRejection::Transition(
                    TransitionError::NotApplicable {
                        state: stored.state,
                        event: DurableSmEvent::Expire,
                    },
                ));
            }
            let stream = record::stream_id(session);
            durable_rows::delete_all_unacked_in_write(tx, &stream).map_err(DurableSmError::from)?;
            durable_rows::delete_resource_snapshot_in_write(tx, &stream)
                .map_err(DurableSmError::from)?;
            record::delete_operations_in_write(tx, session)?;
            stored.window = stored.window.expose_all();
            let (window, _) = stored
                .window
                .acknowledge(
                    stored.window.appended().wire(),
                    waddle_xmpp::stream_management::durable::AckKind::Live,
                )
                .map_err(|_| {
                    LifecycleRejection::Store(DurableSmError::CorruptRecord {
                        field: "outbound window",
                    })
                })?;
            stored.window = window;
            stored.unacked_bytes = 0;
            record::update_in_write(tx, &stored, now)?;
            Ok(Settle::Commit(()))
        })
        .await
    }

    /// The `sm_sessions` and `sm_unacked` stream id of every session that
    /// can still be resumed or is owned. A reader that releases work claimed
    /// under a session id uses it to leave a detached session's claims in
    /// place.
    pub async fn live_stream_ids(
        &self,
    ) -> Result<Vec<waddle_xmpp::pending_delivery::SmSessionId>, DurableSmError> {
        record::live_stream_ids(&self.db).await
    }

    /// Released terminal tombstones last updated before `before`, oldest
    /// first: the rows a purge deletes.
    pub async fn purgeable_terminal(
        &self,
        before: DateTime<Utc>,
        limit: u32,
    ) -> Result<Vec<SmSessionKey>, DurableSmError> {
        record::released_terminal_before(&self.db, before, limit).await
    }

    /// Delete one released terminal tombstone last updated before `before`.
    /// Returns whether a row was deleted.
    ///
    /// An account resource row may name the session, by a foreign key
    /// checked at commit. The caller releases every such row first; a
    /// delete that still fails means a row names the session, and is
    /// repeated after that row is released.
    pub async fn purge_terminal_session(
        &self,
        session: SmSessionKey,
        before: DateTime<Utc>,
    ) -> Result<bool, LifecycleError> {
        self.write(move |tx| {
            let purged = record::purge_released_terminal_session_in_write(tx, session, before)
                .map_err(LifecycleRejection::from)?;
            Ok(Settle::Commit(purged > 0))
        })
        .await
    }

    /// Delete released terminal tombstones last updated before `before`.
    /// Returns how many rows were deleted.
    pub async fn purge_terminal(&self, before: DateTime<Utc>) -> Result<u64, LifecycleError> {
        self.write(move |tx| {
            let purged = record::purge_released_terminal_in_write(tx, before)
                .map_err(LifecycleRejection::from)?;
            Ok(Settle::Commit(purged))
        })
        .await
    }

    /// Run `body` as one write transaction on a session that the caller does
    /// not own: assert the claim and lock it first.
    #[track_caller]
    pub(super) fn write_unowned<T, F>(
        &self,
        session: SmSessionKey,
        claim: Option<&SmClaimFence>,
        body: F,
    ) -> impl Future<Output = Result<T, LifecycleError>> + '_
    where
        T: Send + 'static,
        F: FnOnce(
                &mut WriteTransaction<'_, '_>,
                DurableSessionRecord,
            ) -> Result<Settle<T>, LifecycleRejection>
            + Send
            + 'static,
    {
        let claim = self.write_claim(claim);
        self.write(move |tx| {
            if let Some(claim) = claim.as_ref() {
                if !claim_is_held_in_write(tx, session, claim).map_err(LifecycleRejection::from)? {
                    return Err(LifecycleRejection::ClaimFenceMissing.into());
                }
            }
            let stored = record::load_for_update_in_write(tx, session)
                .map_err(LifecycleRejection::from)?
                .ok_or(LifecycleRejection::UnknownSession)?;
            Ok(body(tx, stored)?)
        })
    }
}

impl WriteFailure for LifecycleError {
    fn not_begun(error: DatabaseError) -> Self {
        LifecycleRejection::Store(error.into()).into()
    }

    fn unconfirmed(error: DatabaseError) -> Self {
        Self::Indeterminate(error.into())
    }
}

fn terminal_session(stored: &DurableSessionRecord) -> TerminalSession {
    TerminalSession {
        session: stored.session,
        full_jid: stored.full_jid.clone(),
        state: stored.state,
        retained_frames: stored.window.outstanding(),
    }
}
