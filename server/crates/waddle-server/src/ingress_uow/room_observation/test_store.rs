//! The observation store as a suite drives it: each repository call runs as
//! one writer command that commits when the call succeeds and rolls back when
//! it fails, in the order the suite makes the calls. It stands in for the
//! interactive transaction the repository no longer offers.

use jid::{BareJid, DomainPart};
use uuid::Uuid;
use waddle_extensions::{
    ConfiguredRoomObserver, RoomObservationOutcome, RoomObservationSubscription,
};
use waddle_xmpp::ingress::{IngressEffectIntent, MessageKey, SemanticDigest};
use waddle_xmpp_core::xep0359::StanzaId;

use crate::db::WriteTransaction;
use crate::ingress::EffectReceiptKey;
use crate::ingress_uow::{
    CanonicalMessageRepository, EffectIntentRepository, EffectReceiptRepository, IngressUnitOfWork,
    IngressUowError, Settle,
};

use super::{
    CapturedRoomSource, ObservationError, ObservationWork, RoomObservationRepository,
    RoomPublication,
};

/// The unit of work a suite's repository calls run on.
pub struct ObservationTx<'a> {
    uow: &'a IngressUnitOfWork,
}

impl<'a> ObservationTx<'a> {
    pub async fn begin(uow: &'a IngressUnitOfWork) -> Result<Self, IngressUowError> {
        Ok(Self { uow })
    }

    /// Every call has committed already.
    pub async fn commit(self) -> Result<(), IngressUowError> {
        Ok(())
    }

    async fn run<T, F>(&self, command: F) -> Result<T, ObservationError>
    where
        T: Send + 'static,
        F: FnOnce(&mut WriteTransaction<'_, '_>) -> Result<T, ObservationError> + Send + 'static,
    {
        self.uow
            .write_command_default(move |write| {
                Ok(match command(write.transaction_mut()) {
                    Ok(value) => Settle::Commit(Ok(value)),
                    Err(error) => Settle::Rollback(Err(error)),
                })
            })
            .await
            .map_err(ObservationError::from)?
    }

    /// Run `command` and roll it back, as a transaction dropped before its
    /// commit.
    pub async fn rolled_back<T, F>(&self, command: F) -> T
    where
        T: Send + 'static,
        F: FnOnce(&mut WriteTransaction<'_, '_>) -> T + Send + 'static,
    {
        self.uow
            .write_command_default(move |write| {
                Ok(Settle::Rollback(command(write.transaction_mut())))
            })
            .await
            .expect("rolled back command")
    }

    /// Record the canonical row of `key`.
    pub async fn record_message(&self, key: MessageKey) {
        self.uow
            .write_command_default(move |write| {
                CanonicalMessageRepository::record_message_in_write(
                    write.transaction_mut(),
                    key,
                    &SemanticDigest::from_storage(1, [7; 32]).expect("digest"),
                    None,
                )?;
                Ok(Settle::Commit(()))
            })
            .await
            .expect("canonical row");
    }

    /// Freeze `intents` as the effects of `key`.
    pub async fn reconcile(
        &self,
        key: MessageKey,
        intents: &[IngressEffectIntent],
    ) -> Result<(), ObservationError> {
        let intents = intents.to_vec();
        self.run(move |tx| {
            EffectIntentRepository::reconcile_in_write(tx, key, &intents, false)
                .map(drop)
                .map_err(|_| ObservationError::Database)
        })
        .await
    }

    /// The receipt identities recorded for `key`.
    pub async fn receipt_keys(&self, key: MessageKey) -> Vec<EffectReceiptKey> {
        self.uow
            .write_command_default(move |write| {
                Ok(Settle::Rollback(EffectReceiptRepository::keys_in_write(
                    write.transaction_mut(),
                    key,
                )?))
            })
            .await
            .expect("receipts")
    }
}

/// [`RoomObservationRepository`] over [`ObservationTx`].
pub struct ObservationRepo;

impl ObservationRepo {
    pub async fn sync_configured(
        tx: &mut ObservationTx<'_>,
        muc_domain: &DomainPart,
        configured: &[ConfiguredRoomObserver],
        now_ms: i64,
    ) -> Result<(), ObservationError> {
        let (muc_domain, configured) = (muc_domain.clone(), configured.to_vec());
        tx.run(move |tx| {
            RoomObservationRepository::sync_configured_in_write(
                tx,
                &muc_domain,
                &configured,
                now_ms,
            )
        })
        .await
    }

    pub async fn capture(
        tx: &mut ObservationTx<'_>,
        source: CapturedRoomSource<'_>,
    ) -> Result<(), ObservationError> {
        let CapturedRoomSource {
            key,
            room,
            message,
            sender,
            intents,
            observed_at,
            correction_target,
        } = source;
        let (room, message, sender) = (room.clone(), message.clone(), sender.clone());
        let (intents, correction_target) = (intents.to_vec(), correction_target.cloned());
        tx.run(move |tx| {
            RoomObservationRepository::capture_in_write(
                tx,
                CapturedRoomSource {
                    key,
                    room: &room,
                    message: &message,
                    sender: &sender,
                    intents: &intents,
                    observed_at,
                    correction_target: correction_target.as_ref(),
                },
            )
        })
        .await
    }

    pub async fn retract(
        tx: &mut ObservationTx<'_>,
        room: &BareJid,
        target: &StanzaId,
        now_ms: i64,
    ) -> Result<(), ObservationError> {
        let (room, target) = (room.clone(), target.clone());
        tx.run(move |tx| RoomObservationRepository::retract_in_write(tx, &room, &target, now_ms))
            .await
    }

    pub async fn claim(
        tx: &mut ObservationTx<'_>,
        subscription: &RoomObservationSubscription,
        now_ms: i64,
    ) -> Result<Option<ObservationWork>, ObservationError> {
        let subscription = subscription.clone();
        tx.run(move |tx| RoomObservationRepository::claim_in_write(tx, &subscription, now_ms))
            .await
    }

    pub async fn start(
        tx: &mut ObservationTx<'_>,
        work: &ObservationWork,
        now_ms: i64,
    ) -> Result<bool, ObservationError> {
        let work = work.clone();
        tx.run(move |tx| RoomObservationRepository::start_in_write(tx, &work, now_ms))
            .await
    }

    pub async fn validate_started(
        tx: &mut ObservationTx<'_>,
        work: &ObservationWork,
        now_ms: i64,
    ) -> Result<bool, ObservationError> {
        let work = work.clone();
        tx.run(move |tx| RoomObservationRepository::validate_started_in_write(tx, &work, now_ms))
            .await
    }

    pub async fn finish(
        tx: &mut ObservationTx<'_>,
        work: &ObservationWork,
        outcome: &RoomObservationOutcome,
        now_ms: i64,
    ) -> Result<bool, ObservationError> {
        let (work, outcome) = (work.clone(), outcome.clone());
        tx.run(move |tx| RoomObservationRepository::finish_in_write(tx, &work, &outcome, now_ms))
            .await
    }

    pub async fn publication(
        tx: &mut ObservationTx<'_>,
        subscription: &RoomObservationSubscription,
        now_ms: i64,
    ) -> Result<Option<RoomPublication>, ObservationError> {
        let subscription = subscription.clone();
        tx.run(move |tx| RoomObservationRepository::publication_in_write(tx, &subscription, now_ms))
            .await
    }

    pub async fn assert_publication(
        tx: &mut ObservationTx<'_>,
        publication: &RoomPublication,
    ) -> Result<bool, ObservationError> {
        let publication = publication.clone();
        tx.run(move |tx| RoomObservationRepository::assert_publication_in_write(tx, &publication))
            .await
    }

    pub async fn mark_published(
        tx: &mut ObservationTx<'_>,
        id: &Uuid,
        now_ms: i64,
    ) -> Result<bool, ObservationError> {
        let id = *id;
        tx.run(move |tx| RoomObservationRepository::mark_published_in_write(tx, &id, now_ms))
            .await
    }

    /// The scheduler's scan, which only reads.
    pub async fn due_rooms(
        tx: &mut ObservationTx<'_>,
        muc_domain: &DomainPart,
        observer: &ConfiguredRoomObserver,
        after: Option<&BareJid>,
        now_ms: i64,
        limit: u32,
    ) -> Result<Vec<BareJid>, ObservationError> {
        let mut read = tx.uow.begin_read().await?;
        let rooms = RoomObservationRepository::due_rooms(
            &mut read, muc_domain, observer, after, now_ms, limit,
        )
        .await?;
        read.commit().await?;
        Ok(rooms)
    }
}
