//! The synchronous twins of the source functions the ingress commit reaches,
//! for the commit transaction once it runs as one writer closure. Each twin
//! issues the same statements in the same order as its awaited function,
//! shares its SQL, parameters and decisions, and refuses the same way.
//! Until the commit switches, their only caller is `test_support`.

use jid::BareJid;
use waddle_extensions::RoomObservationSubscription;
use waddle_xmpp::ingress::MessageKey;
use waddle_xmpp_core::xep0359;

use crate::db::WriteTransaction;
use crate::ingress_uow::{EffectDescendantRepository, EffectReceiptRepository};

use super::sources::{
    active_subscription_params, canonical_lock_set, decode_source, insert_source_params,
    insert_work_params, mapped_source_key, message_keys, new_message_source, pending_work,
    publications_to_settle, record_revision_params, require_mapped_to, require_root_locked,
    require_work_locked, retract_lookup_params, revise_source_params, revised_source,
    root_work_params, roots_for_target_params, sent_by, source_key_params, subscription_is_active,
    terminal_identity, terminal_receipt_params, tracked_new_source, CaptureInput, PreparedCapture,
    SourceStage, StaleSource, StoredSource, ACTIVE_SUBSCRIPTION_SQL, INSERT_SOURCE_SQL,
    INSERT_WORK_SQL, LOAD_SOURCE_SQL, PENDING_WORK_SQL, RECORD_REVISION_SQL, RETRACT_LOOKUP_SQL,
    RETRACT_SQL, REVISE_SOURCE_SQL, ROOTS_FOR_TARGET_SQL, SOURCE_FOR_TARGET_SQL,
    STALE_PUBLICATIONS_SQL, STALE_WORK_SQL, TERMINAL_RECEIPT_SQL, WORK_KEYS_FOR_SOURCE_SQL,
};
use super::work::{canonical_lock_outcome, canonical_order};
use super::{CapturedRoomSource, ObservationError};

/// [`super::work::lock_canonical_keys`] inside a synchronous write closure.
pub(super) fn lock_canonical_keys_in_write(
    tx: &mut WriteTransaction<'_, '_>,
    keys: &[MessageKey],
) -> Result<(), ObservationError> {
    for key in canonical_order(keys) {
        canonical_lock_outcome(EffectDescendantRepository::lock_raw_in_write(tx, key))?;
    }
    Ok(())
}

/// [`super::sources::active_subscription`] inside a synchronous write closure.
pub(super) fn active_subscription_in_write(
    tx: &mut WriteTransaction<'_, '_>,
    subscription: &RoomObservationSubscription,
) -> Result<bool, ObservationError> {
    let row = tx.query_one(
        ACTIVE_SUBSCRIPTION_SQL,
        active_subscription_params(subscription),
    )?;
    subscription_is_active(row.as_ref(), subscription)
}

/// [`super::sources::load_source`] inside a synchronous write closure.
pub(super) fn load_source_in_write(
    tx: &mut WriteTransaction<'_, '_>,
    key: MessageKey,
) -> Result<Option<StoredSource>, ObservationError> {
    tx.query_one(LOAD_SOURCE_SQL, source_key_params(key))?
        .as_ref()
        .map(decode_source)
        .transpose()
}

pub(super) fn prelock_sources_in_write(
    tx: &mut WriteTransaction<'_, '_>,
    roots: &[MessageKey],
    additional: &[MessageKey],
) -> Result<Vec<MessageKey>, ObservationError> {
    let mut work_keys = Vec::new();
    for root in roots {
        let rows = tx.query(WORK_KEYS_FOR_SOURCE_SQL, root_work_params(*root))?;
        work_keys.extend(message_keys(rows)?);
    }
    let keys = canonical_lock_set(additional, roots, work_keys);
    lock_canonical_keys_in_write(tx, &keys)?;
    Ok(keys)
}

pub(super) fn assert_source_locks_in_write(
    tx: &mut WriteTransaction<'_, '_>,
    root: MessageKey,
    locked: &[MessageKey],
) -> Result<(), ObservationError> {
    require_root_locked(root, locked)?;
    let rows = tx.query(WORK_KEYS_FOR_SOURCE_SQL, root_work_params(root))?;
    require_work_locked(&message_keys(rows)?, locked)
}

fn roots_for_target_in_write(
    tx: &mut WriteTransaction<'_, '_>,
    room: &BareJid,
    stanza_id: &str,
) -> Result<Vec<MessageKey>, ObservationError> {
    message_keys(tx.query(
        ROOTS_FOR_TARGET_SQL,
        roots_for_target_params(room, stanza_id),
    )?)
}

pub(super) fn settle_publications_in_write(
    tx: &mut WriteTransaction<'_, '_>,
    rows: crate::db::Rows,
    now_ms: i64,
) -> Result<(), ObservationError> {
    let (ids, now) = publications_to_settle(rows, now_ms)?;
    for id in ids {
        EffectDescendantRepository::settle_all_raw_in_write(tx, id, now)?;
    }
    Ok(())
}

pub(super) fn terminal_receipt_in_write(
    tx: &mut WriteTransaction<'_, '_>,
    subscription: &RoomObservationSubscription,
    key: MessageKey,
    category: &'static str,
    now_ms: i64,
) -> Result<(), ObservationError> {
    let (kind, hash) = terminal_identity(subscription);
    EffectReceiptRepository::record_receipt_in_write(tx, key, kind, &hash)?;
    tx.execute(
        TERMINAL_RECEIPT_SQL,
        terminal_receipt_params(subscription, key, category, now_ms)?,
    )?;
    Ok(())
}

fn stale_source_work_in_write(
    tx: &mut WriteTransaction<'_, '_>,
    source_key: MessageKey,
    before_revision: Option<u64>,
    category: &'static str,
    now_ms: i64,
) -> Result<(), ObservationError> {
    let stale = StaleSource::new(source_key, before_revision, category, now_ms)?;
    let pending = pending_work(tx.query(PENDING_WORK_SQL, stale.pending_params())?)?;
    tx.execute(STALE_WORK_SQL, stale.work_params())?;
    let publications = tx.query(STALE_PUBLICATIONS_SQL, stale.publication_params())?;
    settle_publications_in_write(tx, publications, stale.now_ms())?;
    for work in pending {
        let (subscription, message_key) = work.into_parts()?;
        terminal_receipt_in_write(
            tx,
            &subscription,
            message_key,
            stale.category(),
            stale.now_ms(),
        )?;
    }
    Ok(())
}

fn source_for_authoritative_target_in_write(
    tx: &mut WriteTransaction<'_, '_>,
    room: &BareJid,
    sender: &BareJid,
    target: &xep0359::StanzaId,
) -> Result<Option<StoredSource>, ObservationError> {
    if !super::sources::is_room_target(room, target) {
        return Ok(None);
    }
    let row = tx.query_one(
        SOURCE_FOR_TARGET_SQL,
        super::sources::revision_lookup_params(room, target.id.as_str()),
    )?;
    let Some(key) = mapped_source_key(row)? else {
        return Ok(None);
    };
    Ok(load_source_in_write(tx, key)?.and_then(|stored| sent_by(stored, sender)))
}

fn record_revision_mapping_in_write(
    tx: &mut WriteTransaction<'_, '_>,
    room: &BareJid,
    stanza_id: &waddle_extensions::StanzaId,
    source_key: MessageKey,
) -> Result<(), ObservationError> {
    tx.execute(
        RECORD_REVISION_SQL,
        record_revision_params(room, stanza_id, source_key),
    )?;
    let row = tx.query_one(
        SOURCE_FOR_TARGET_SQL,
        super::sources::revision_lookup_params(room, stanza_id.as_str()),
    )?;
    require_mapped_to(row, source_key)
}

fn refuse_in_write(
    tx: &mut WriteTransaction<'_, '_>,
    subscriptions: &[RoomObservationSubscription],
    input: &CaptureInput<'_>,
    category: &'static str,
) -> Result<(), ObservationError> {
    for subscription in subscriptions {
        terminal_receipt_in_write(tx, subscription, input.key, category, input.now_ms)?;
    }
    Ok(())
}

fn track_source_in_write(
    tx: &mut WriteTransaction<'_, '_>,
    input: &CaptureInput<'_>,
    prepared: &PreparedCapture<'_>,
    locked_keys: &[MessageKey],
) -> Result<SourceStage, ObservationError> {
    let (source_key, source) = if input.is_correction() {
        let target = match input.correction_target() {
            Ok(target) => target,
            Err(category) => return Ok(SourceStage::Refused(category)),
        };
        let Some(stored) =
            source_for_authoritative_target_in_write(tx, input.room, input.sender, target)?
        else {
            return Ok(SourceStage::Refused("unknown_correction_target"));
        };
        assert_source_locks_in_write(tx, stored.key, locked_keys)?;
        if stored.retracted {
            return Ok(SourceStage::Refused("retracted_source"));
        }
        let source = match revised_source(&stored.source, prepared, input.now)? {
            Some(revised) => {
                tx.execute(
                    REVISE_SOURCE_SQL,
                    revise_source_params(stored.key, &revised)?,
                )?;
                stale_source_work_in_write(
                    tx,
                    stored.key,
                    Some(revised.revision.get()),
                    "superseded",
                    input.now_ms,
                )?;
                revised
            }
            None => stored.source,
        };
        record_revision_mapping_in_write(tx, input.room, &prepared.stanza_id, stored.key)?;
        (stored.key, source)
    } else {
        let origin = match input.origin_id() {
            Ok(origin) => origin,
            Err(category) => return Ok(SourceStage::Refused(category)),
        };
        let proposed = new_message_source(input, prepared, origin)?;
        tx.execute(INSERT_SOURCE_SQL, insert_source_params(input, &proposed)?)?;
        let stored = load_source_in_write(tx, input.key)?;
        let Some(source) = tracked_new_source(stored, &proposed)? else {
            return Ok(SourceStage::Skipped);
        };
        record_revision_mapping_in_write(tx, input.room, &prepared.stanza_id, input.key)?;
        (input.key, source)
    };
    Ok(SourceStage::Tracked(source_key, source))
}

/// [`super::sources::capture`] inside a synchronous write closure.
pub(super) fn capture_in_write(
    tx: &mut WriteTransaction<'_, '_>,
    source: CapturedRoomSource<'_>,
) -> Result<(), ObservationError> {
    let input = CaptureInput::new(source);
    let roots = match input.root_target() {
        Some(target) => roots_for_target_in_write(tx, input.room, target)?,
        None => Vec::new(),
    };
    let locked_keys = prelock_sources_in_write(tx, &roots, &[input.key])?;
    let candidates = input.candidates();
    if input.nothing_to_observe(&candidates) {
        return Ok(());
    }
    let mut active = Vec::new();
    for subscription in candidates {
        if active_subscription_in_write(tx, &subscription)? {
            active.push(subscription);
        } else {
            terminal_receipt_in_write(
                tx,
                &subscription,
                input.key,
                "subscription_unavailable",
                input.now_ms,
            )?;
        }
    }
    if input.nothing_to_observe(&active) {
        return Ok(());
    }
    let prepared = match input.prepare() {
        Ok(prepared) => prepared,
        Err(category) => return refuse_in_write(tx, &active, &input, category),
    };
    let (source_key, source) = match track_source_in_write(tx, &input, &prepared, &locked_keys)? {
        SourceStage::Tracked(source_key, source) => (source_key, source),
        SourceStage::Refused(category) => return refuse_in_write(tx, &active, &input, category),
        SourceStage::Skipped => return Ok(()),
    };
    let body = match input.observer_body(&prepared) {
        Ok(body) => body,
        Err(category) => return refuse_in_write(tx, &active, &input, category),
    };
    for subscription in &active {
        tx.execute(
            INSERT_WORK_SQL,
            insert_work_params(&input, subscription, source_key, &source, &body)?,
        )?;
    }
    Ok(())
}

/// [`super::sources::retract`] inside a synchronous write closure.
pub(super) fn retract_in_write(
    tx: &mut WriteTransaction<'_, '_>,
    room: &BareJid,
    target: &xep0359::StanzaId,
    now_ms: i64,
) -> Result<(), ObservationError> {
    if !super::sources::is_room_target(room, target) {
        return Ok(());
    }
    let roots = roots_for_target_in_write(tx, room, &target.id)?;
    let locked_keys = prelock_sources_in_write(tx, &roots, &[])?;
    let Some(row) = tx.query_one(RETRACT_LOOKUP_SQL, retract_lookup_params(room, target))? else {
        return Ok(());
    };
    let source = decode_source(&row)?;
    assert_source_locks_in_write(tx, source.key, &locked_keys)?;
    if source.retracted {
        return Ok(());
    }
    tx.execute(RETRACT_SQL, source_key_params(source.key))?;
    stale_source_work_in_write(tx, source.key, None, "retracted", now_ms)
}
