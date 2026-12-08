//! Store a frozen system archive only after its authorizing room mutation.
use crate::db::WriteTransaction;
use crate::ingress::decision::{EffectReceiptKey, IngressDecision};
use crate::ingress_uow::IngressUnitOfWork;
use crate::ingress_uow::{
    settle_recorded_in_write, CanonicalMessageRepository, EffectIntentRepository, IngressUowError,
    MamArchiveRepository, Settle,
};
use crate::server::routes::interpret::effects::room::ExternalRoomEffect;
use crate::server::routes::interpret::effects::{EffectOutcome, SettledCompletion, SettledOutcome};
use waddle_xmpp::ingress::MessageKey;
use waddle_xmpp::mam::MamTxStoreOutcome;

pub(super) async fn execute(
    uow: &IngressUnitOfWork,
    decision: &IngressDecision,
    index: usize,
    effect: &ExternalRoomEffect,
) -> EffectOutcome {
    match store(uow, decision, index, effect).await {
        Ok(settled) => EffectOutcome::Settled(settled),
        Err(error) => {
            tracing::warn!(%error, "deferred system archive failed");
            EffectOutcome::Unavailable
        }
    }
}

/// How long the command waits for the tenant's writer before it gives up and
/// never runs: the lock bound this effect's transaction was opened with.
const WRITER_ACQUISITION: std::time::Duration = std::time::Duration::from_millis(100);

async fn store(
    uow: &IngressUnitOfWork,
    decision: &IngressDecision,
    index: usize,
    effect: &ExternalRoomEffect,
) -> Result<SettledOutcome, IngressUowError> {
    let ExternalRoomEffect::ArchiveAfterPin { room, message, .. } = effect else {
        return Err(IngressUowError::EffectIntentMessageMissing);
    };
    let (room, message) = (room.clone(), message.clone());
    let key = decision.message_key;
    let receipts = decision.external_receipts[index].clone();
    // One write transaction with no await while the writer is held. `None`
    // rolls back and preserves the unresolved archive obligation for
    // tombstones and expired archives.
    let persisted = uow
        .write_command(WRITER_ACQUISITION, move |write| {
            Ok(
                match store_in_write(write.transaction_mut(), key, &receipts, &room, &message)? {
                    Some(persisted) => Settle::Commit(Some(persisted)),
                    None => Settle::Rollback(None),
                },
            )
        })
        .await?;
    let Some(persisted) = persisted else {
        return Ok(SettledOutcome {
            refusal: None,
            persisted: Vec::new(),
            completion: SettledCompletion::Incomplete,
            detached: None,
        });
    };
    Ok(SettledOutcome {
        refusal: None,
        persisted,
        completion: SettledCompletion::Complete,
        detached: None,
    })
}

/// The archive row to write and the position the recorded authority expects
/// for it.
struct ArchivePlan {
    expectation: waddle_xmpp::mam::ArchiveExpectation,
    /// The payload the accepted system broadcast owns, when it recorded one.
    restored: Option<waddle_xmpp::mam::ArchivedMessage>,
}

/// Derive the archive expectation and payload from the recorded intents.
fn plan(
    key: MessageKey,
    recorded: &[waddle_xmpp::ingress::IngressEffectIntent],
    room: &jid::BareJid,
    message: &waddle_xmpp::mam::ArchivedMessage,
) -> Result<ArchivePlan, IngressUowError> {
    let expectation = crate::ingress::archive_authority::expectation(key, recorded, room, message);
    // Pin replanning can produce different human-readable text (for example
    // after a nickname change). The accepted system broadcast owns the archive
    // payload as well as its live copies; a fresh prototype is not authority.
    let source = recorded.iter().find_map(|intent| match intent {
        waddle_xmpp::ingress::IngressEffectIntent::RouteMucSystemBroadcast {
            room: saved,
            route_identity: waddle_xmpp::ingress::EffectMessageIdentity::StanzaId(id),
            system_message: Some(payload),
            ..
        } if saved == room && id.by == *room && id.id == message.id => Some(payload.message()),
        _ => None,
    });
    let restored = if let Some(source) = source {
        let archived_at = match &expectation {
            waddle_xmpp::mam::ArchiveExpectation::Existing { archived_at, .. } => *archived_at,
            waddle_xmpp::mam::ArchiveExpectation::Fresh => message.timestamp,
        };
        Some(
            crate::server::routes::interpret::project_groupchat_archive(
                room,
                source,
                message.id.clone(),
                archived_at,
                Some(0),
                None,
            )
            .ok_or(IngressUowError::EffectIntentMessageMissing)?,
        )
    } else {
        None
    };
    Ok(ArchivePlan {
        expectation,
        restored,
    })
}

/// The recorded intents whose receipts this effect fulfils.
fn fulfilled(
    receipts: &[EffectReceiptKey],
    intents: Vec<waddle_xmpp::ingress::IngressEffectIntent>,
) -> Result<Vec<waddle_xmpp::ingress::IngressEffectIntent>, IngressUowError> {
    let mut evidence = Vec::new();
    for intent in intents {
        if receipts.contains(&crate::ingress::receipt_key(&intent)?) {
            evidence.push(intent);
        }
    }
    Ok(evidence)
}

/// Apply archive-after-pin and receipt settlement inside the writer closure's
/// transaction. `None` asks for a rollback for tombstones and expired
/// archives.
fn store_in_write(
    tx: &mut WriteTransaction<'_, '_>,
    key: Option<MessageKey>,
    receipts: &[EffectReceiptKey],
    room: &jid::BareJid,
    message: &waddle_xmpp::mam::ArchivedMessage,
) -> Result<Option<Vec<waddle_xmpp::ingress::IngressEffectIntent>>, IngressUowError> {
    let key = key.ok_or(IngressUowError::EffectIntentMessageMissing)?;
    if !CanonicalMessageRepository::lock_in_write(tx, key)? {
        return Err(IngressUowError::EffectIntentMessageMissing);
    }
    let recorded = EffectIntentRepository::load_in_write(tx, key)?;
    let ArchivePlan {
        expectation,
        restored,
    } = plan(key, &recorded, room, message)?;
    let message = restored.as_ref().unwrap_or(message);
    let outcome = MamArchiveRepository::store_in_write(tx, room, message, expectation)?;
    if matches!(
        outcome,
        MamTxStoreOutcome::TombstoneHit(_) | MamTxStoreOutcome::Expired(_)
    ) {
        return Ok(None);
    }
    crate::ingress::archive_authority::finalize_in_write(
        tx, key, &recorded, room, message, &outcome,
    )?;
    let evidence = fulfilled(receipts, EffectIntentRepository::load_in_write(tx, key)?)?;
    Ok(Some(settle_recorded_in_write(tx, key, &evidence)?))
}
