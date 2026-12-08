//! Durable predecessors for archive-bearing delivery copies.
//!
//! Registration shares the archive insert transaction and its counter lock.
//! Readiness never acquires canonical locks or executes predecessor work;
//! callers bound any re-probes and defer persistent barriers to recovery.
use crate::db::Database;
use crate::db::Row;
use crate::db::Rows;
use crate::db::WriteTransaction;
use crate::ingress_substrate::IngressSubstrateError;
use jid::{BareJid, FullJid};
use waddle_xmpp::ingress::MessageKey;
use waddle_xmpp::mam::ArchiveOrdinal;
use waddle_xmpp::pending_delivery::PendingRowId;

use super::{EffectReceiptRepository, IngressUowError, IngressUowTransaction};
use crate::ingress::decision::EffectReceiptKey;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum DispatchTarget {
    Resource(FullJid),
    /// A frozen obligation whose resource audience is not yet known.
    ArchiveWide,
    /// An archived offline copy remains owed while its pending row exists.
    Pending(PendingRowId),
}

#[derive(Clone, Debug)]
pub(crate) struct ArchiveDispatchObligation {
    pub receipt: EffectReceiptKey,
    pub target: DispatchTarget,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum DispatchReadiness {
    Ready,
    Completed,
    /// Keys belong to recoverable canonical predecessors. An empty list still
    /// means blocked when an independently promoted pending copy is earlier.
    Blocked(Vec<MessageKey>),
}

pub(crate) struct ArchiveDispatchRepository;

const PINNED_ROW_SQL: &str = "SELECT 1 FROM pending_delivery WHERE row_id = ? AND recipient_jid = ? AND payload_kind = 'archived' AND archive_stanza_by = ? AND archive_stanza_id = ?";
const STORED_ORDINAL_SQL: &str =
    "SELECT archive_seq FROM mam_messages WHERE room_jid = ? AND (id = ? OR stanza_id = ?)";
const PIN_DISPATCH_SQL: &str = "INSERT INTO ingress_archive_dispatch (archive_jid, archive_seq, message_key, kind, semantic_identity_hash, resource, pending_row_id) VALUES (?, ?, ?, ?, ?, '', ?) ON CONFLICT DO NOTHING";

/// The recipient and archive stamp a pending handoff pins; any other pairing
/// of intent and row is a conflict.
fn pin_target<'a>(
    intent: &'a waddle_xmpp::ingress::IngressEffectIntent,
    row: &'a waddle_xmpp::pending_delivery::PendingRow,
) -> Result<(&'a BareJid, &'a waddle_xmpp_core::xep0359::StanzaId), IngressUowError> {
    use waddle_xmpp::ingress::IngressEffectIntent;
    use waddle_xmpp::pending_delivery::PendingPayload;
    match (intent, &row.payload) {
        (IngressEffectIntent::RouteDirect { recipient, .. }, PendingPayload::Archived(stamp))
            if recipient == &row.recipient =>
        {
            Ok((recipient, stamp))
        }
        _ => Err(IngressUowError::EffectIntentConflict),
    }
}

/// The archive ordinal the recorded authority carries for `stamp`: `None`
/// when no recorded archive authority matches, `Some(None)` when it matches
/// without a minted ordinal. The intent itself must be recorded.
fn recorded_pin_ordinal(
    recorded: &[waddle_xmpp::ingress::IngressEffectIntent],
    intent: &waddle_xmpp::ingress::IngressEffectIntent,
    recipient: &BareJid,
    stamp: &waddle_xmpp_core::xep0359::StanzaId,
) -> Result<Option<Option<ArchiveOrdinal>>, IngressUowError> {
    use waddle_xmpp::ingress::IngressEffectIntent;
    if !recorded.contains(intent) {
        return Err(IngressUowError::EffectIntentConflict);
    }
    Ok(recorded.iter().find_map(|recorded| match recorded {
        IngressEffectIntent::ArchiveAuthoritative {
            archive,
            by,
            stanza_id,
            ordinal,
            ..
        } if archive == recipient && by == &stamp.by.to_bare() && stanza_id == stamp => {
            Some(*ordinal)
        }
        _ => None,
    }))
}

impl ArchiveDispatchRepository {
    /// Supplemental offline custody beneath the original direct-route effect,
    /// inside a synchronous write closure. The caller holds canonical and
    /// physical pending locks. Existing resource audiences stay frozen; no new
    /// archive position or effect is minted.
    pub(crate) fn pin_pending_handoff_in_write(
        tx: &mut WriteTransaction<'_, '_>,
        key: MessageKey,
        intent: &waddle_xmpp::ingress::IngressEffectIntent,
        row: &waddle_xmpp::pending_delivery::PendingRow,
        physical_id: &PendingRowId,
    ) -> Result<bool, IngressUowError> {
        let (recipient, stamp) = pin_target(intent, row)?;
        let recorded = super::EffectIntentRepository::load_in_write(tx, key)?;
        let Some(recorded_ordinal) = recorded_pin_ordinal(&recorded, intent, recipient, stamp)?
        else {
            return Ok(false);
        };
        if tx
            .query_one(
                PINNED_ROW_SQL,
                crate::db_params![
                    physical_id.as_str(),
                    recipient.to_string(),
                    stamp.by.to_bare().to_string(),
                    stamp.id.clone()
                ],
            )?
            .is_none()
        {
            return Err(IngressUowError::EffectIntentConflict);
        }
        let ordinal = match recorded_ordinal {
            Some(ordinal) => ordinal,
            None => {
                let mut rows = tx.query(
                    STORED_ORDINAL_SQL,
                    crate::db_params![recipient.to_string(), stamp.id.clone(), stamp.id.clone()],
                )?;
                let Some(stored) = rows.next_row() else {
                    return Ok(false);
                };
                let ordinal = ArchiveOrdinal::from_storage(stored.get::<i64>(0)?)
                    .map_err(|_| IngressUowError::EffectIntentConflict)?;
                if rows.next_row().is_some() {
                    return Err(IngressUowError::EffectIntentConflict);
                }
                ordinal
            }
        };
        let receipt = crate::ingress::receipt_key(intent)?;
        for position in Self::positions_in_write(tx, key, &receipt)? {
            if position.archive == *recipient && position.ordinal != ordinal {
                return Err(IngressUowError::EffectIntentConflict);
            }
        }
        tx.execute(
            PIN_DISPATCH_SQL,
            crate::db_params![
                recipient.to_string(),
                ordinal.to_storage(),
                key.to_storage().to_string(),
                receipt.kind.to_storage(),
                receipt.semantic_identity_hash.to_vec(),
                physical_id.as_str(),
            ],
        )?;
        Ok(true)
    }

    pub(crate) async fn positions(
        tx: &mut IngressUowTransaction<'_>,
        key: MessageKey,
        receipt: &EffectReceiptKey,
    ) -> Result<Vec<waddle_xmpp::stream_management::ArchiveDispatchPosition>, IngressUowError> {
        let transaction = tx.transaction_mut();
        let query = positions_query();
        let rows = transaction
            .query(
                query,
                crate::db_params![
                    key.to_storage().to_string(),
                    receipt.kind.to_storage(),
                    receipt.semantic_identity_hash.to_vec()
                ],
            )
            .await?;
        decode_positions(rows).await
    }

    /// [`Self::positions`] inside a synchronous write closure.
    pub(crate) fn positions_in_write(
        tx: &mut WriteTransaction<'_, '_>,
        key: MessageKey,
        receipt: &EffectReceiptKey,
    ) -> Result<Vec<waddle_xmpp::stream_management::ArchiveDispatchPosition>, IngressUowError> {
        let mut rows = tx.query(
            positions_query(),
            crate::db_params![
                key.to_storage().to_string(),
                receipt.kind.to_storage(),
                receipt.semantic_identity_hash.to_vec()
            ],
        )?;
        let mut positions = Vec::new();
        while let Some(row) = rows.next_row() {
            positions.push(decode_dispatch_position(&row)?);
        }
        Ok(positions)
    }

    pub(crate) async fn positions_pooled(
        db: &Database,
        key: MessageKey,
        receipt: &EffectReceiptKey,
    ) -> Result<Vec<waddle_xmpp::stream_management::ArchiveDispatchPosition>, IngressUowError> {
        let conn = db.guard().await?;
        let rows = conn
            .query(
                positions_query(),
                crate::db_params![
                    key.to_storage().to_string(),
                    receipt.kind.to_storage(),
                    receipt.semantic_identity_hash.to_vec()
                ],
            )
            .await?;
        decode_positions(rows).await
    }
    /// The caller holds canonical authority and the archive counter lock.
    /// Retrying the same registration is harmless; moving it is rejected.
    pub(crate) async fn record(
        tx: &mut IngressUowTransaction<'_>,
        key: MessageKey,
        archive: &BareJid,
        ordinal: ArchiveOrdinal,
        obligations: &[ArchiveDispatchObligation],
    ) -> Result<(), IngressUowError> {
        validate_registration(tx, key, archive, ordinal, obligations).await?;
        let transaction = tx.transaction_mut();
        for obligation in obligations {
            transaction
                .execute(
                    REGISTER_DISPATCH_SQL,
                    registration_params(key, archive, ordinal, obligation, true),
                )
                .await?;
            let mut rows = transaction
                .query(
                    REGISTERED_POSITION_SQL,
                    registration_params(key, archive, ordinal, obligation, false),
                )
                .await?;
            let row = rows
                .next()
                .await?
                .ok_or(IngressUowError::EffectIntentMessageMissing)?;
            verify_registered_position(row.get(0)?, ordinal)?;
        }
        Ok(())
    }

    /// [`Self::record`] inside a synchronous write closure.
    pub(crate) fn record_in_write(
        tx: &mut WriteTransaction<'_, '_>,
        key: MessageKey,
        archive: &BareJid,
        ordinal: ArchiveOrdinal,
        obligations: &[ArchiveDispatchObligation],
    ) -> Result<(), IngressUowError> {
        validate_registration_in_write(tx, key, archive, ordinal, obligations)?;
        for obligation in obligations {
            tx.execute(
                REGISTER_DISPATCH_SQL,
                registration_params(key, archive, ordinal, obligation, true),
            )?;
            let row = tx
                .query_one(
                    REGISTERED_POSITION_SQL,
                    registration_params(key, archive, ordinal, obligation, false),
                )?
                .ok_or(IngressUowError::EffectIntentMessageMissing)?;
            verify_registered_position(row.get(0)?, ordinal)?;
        }
        Ok(())
    }

    /// `None` checks every recorded copy of this receipt. A concrete resource
    /// also conflicts with archive-wide predecessors. Non-archive receipts
    /// have no registrations and are ready. This is an admission check, not an
    /// I/O lease: delivery must use the exact idempotent append identity.
    pub(crate) async fn readiness(
        tx: &mut IngressUowTransaction<'_>,
        key: MessageKey,
        receipt: &EffectReceiptKey,
        resource: Option<&FullJid>,
        stream: Option<&waddle_xmpp::pending_delivery::SmSessionId>,
    ) -> Result<DispatchReadiness, IngressUowError> {
        if EffectReceiptRepository::contains(tx, key, receipt.kind, &receipt.semantic_identity_hash)
            .await?
        {
            return Ok(DispatchReadiness::Completed);
        }
        if let Some(resource) = resource {
            if resource_completed(tx, key, receipt, resource).await? {
                return Ok(DispatchReadiness::Completed);
            }
        }
        predecessors(tx, key, receipt, resource, stream).await
    }

    /// A flush has already completed its enqueue receipt, but must still obey
    /// earlier archive positions. Its own row is never its predecessor.
    pub(crate) async fn readiness_pending(
        tx: &mut IngressUowTransaction<'_>,
        resource: &FullJid,
        row_id: &PendingRowId,
        stream: Option<&waddle_xmpp::pending_delivery::SmSessionId>,
    ) -> Result<DispatchReadiness, IngressUowError> {
        let recipient = resource.to_bare();
        let transaction = tx.transaction_mut();
        let mut positions = {
            let mut rows = transaction.query(
                "SELECT DISTINCT archive_jid, archive_seq, resource FROM ingress_archive_dispatch WHERE archive_jid = ? AND pending_row_id = ?",
                crate::db_params![recipient.to_string(), row_id.as_str()],
            ).await?;
            let mut positions = Vec::new();
            while let Some(row) = rows.next().await? {
                positions.push(decode_position(&row)?);
            }
            drop(rows);
            positions
        };
        if positions.is_empty() && pending_store_exists(tx).await? {
            // SM detach promotion is an independent pending producer; recover
            // its position directly from its typed archive pointer.
            let sql = format!(
                "SELECT p.archive_stanza_by, {PENDING_ORDINAL}, '' FROM pending_delivery p WHERE p.row_id = ? AND p.recipient_jid = ? AND p.payload_kind = 'archived' AND {PENDING_ORDINAL} IS NOT NULL"
            );
            let mut rows = tx
                .transaction_mut()
                .query(
                    &sql,
                    crate::db_params![row_id.as_str(), recipient.to_string()],
                )
                .await?;
            if let Some(row) = rows.next().await? {
                positions.push(decode_position(&row)?);
            }
        }
        // The flush has selected its actual destination. Copies owed only to
        // another resource are outside this ordering chain; earlier pending
        // rows retain their wildcard registrations and still block this copy.
        for position in &mut positions {
            position.resource = Some(resource.clone());
        }
        positions_ready(tx, positions, stream).await
    }
}

fn positions_query() -> &'static str {
    {
        "SELECT DISTINCT archive_jid, archive_seq FROM ingress_archive_dispatch WHERE message_key = ? AND kind = ? AND semantic_identity_hash = ? ORDER BY archive_jid, archive_seq"
    }
}

async fn decode_positions(
    mut rows: Rows,
) -> Result<Vec<waddle_xmpp::stream_management::ArchiveDispatchPosition>, IngressUowError> {
    let mut positions = Vec::new();
    while let Some(row) = rows.next().await? {
        positions.push(decode_dispatch_position(&row)?);
    }
    Ok(positions)
}

fn decode_dispatch_position(
    row: &Row,
) -> Result<waddle_xmpp::stream_management::ArchiveDispatchPosition, IngressUowError> {
    let archive: String = row.get(0)?;
    let ordinal: i64 = row.get(1)?;
    Ok(waddle_xmpp::stream_management::ArchiveDispatchPosition {
        archive: archive
            .parse()
            .map_err(|_| IngressUowError::EffectIntentConflict)?,
        ordinal: ArchiveOrdinal::from_storage(ordinal)
            .map_err(|_| IngressUowError::EffectIntentConflict)?,
    })
}

const REGISTER_DISPATCH_SQL: &str = "INSERT INTO ingress_archive_dispatch (archive_jid, archive_seq, message_key, kind, semantic_identity_hash, resource, pending_row_id) VALUES (?, ?, ?, ?, ?, ?, ?) ON CONFLICT DO NOTHING";
const REGISTERED_POSITION_SQL: &str = "SELECT archive_seq FROM ingress_archive_dispatch WHERE archive_jid = ? AND message_key = ? AND kind = ? AND semantic_identity_hash = ? AND resource = ? AND pending_row_id = ?";
const STORED_REGISTRATION_SQL: &str = "SELECT archive_seq, resource, pending_row_id FROM ingress_archive_dispatch WHERE archive_jid = ? AND message_key = ? AND kind = ? AND semantic_identity_hash = ?";

/// The binds of [`REGISTER_DISPATCH_SQL`] (`insert`) or
/// [`REGISTERED_POSITION_SQL`]. Empty is a storage-only wildcard; protocol
/// boundaries remain typed.
fn registration_params(
    key: MessageKey,
    archive: &BareJid,
    ordinal: ArchiveOrdinal,
    obligation: &ArchiveDispatchObligation,
    insert: bool,
) -> Vec<crate::db::Value> {
    let resource = match &obligation.target {
        DispatchTarget::Resource(resource) => resource.to_string(),
        DispatchTarget::ArchiveWide | DispatchTarget::Pending(_) => String::new(),
    };
    let pending = match &obligation.target {
        DispatchTarget::Pending(id) => id.as_str(),
        _ => "",
    };
    let receipt = &obligation.receipt;
    if insert {
        crate::db_params![
            archive.to_string(),
            ordinal.to_storage(),
            key.to_storage().to_string(),
            receipt.kind.to_storage(),
            receipt.semantic_identity_hash.to_vec(),
            resource,
            pending
        ]
    } else {
        crate::db_params![
            archive.to_string(),
            key.to_storage().to_string(),
            receipt.kind.to_storage(),
            receipt.semantic_identity_hash.to_vec(),
            resource,
            pending
        ]
    }
}

fn verify_registered_position(stored: i64, ordinal: ArchiveOrdinal) -> Result<(), IngressUowError> {
    if stored != ordinal.to_storage() {
        return Err(IngressUowError::EffectIntentConflict);
    }
    Ok(())
}

/// One receipt's complete target set, as supplied to a registration.
struct ExpectedRegistration<'a> {
    receipt: &'a EffectReceiptKey,
    targets: Vec<&'a DispatchTarget>,
    /// A typed handoff pin adds physical custody without rewriting the
    /// original direct-route resource audience.
    supplemental_pending: bool,
}

/// Each distinct receipt of `obligations`, with every target supplied for it.
fn expected_registrations(
    obligations: &[ArchiveDispatchObligation],
) -> Vec<ExpectedRegistration<'_>> {
    let mut registrations = Vec::new();
    for (index, obligation) in obligations.iter().enumerate() {
        if obligations[..index]
            .iter()
            .any(|prior| prior.receipt == obligation.receipt)
        {
            continue;
        }
        let targets = obligations
            .iter()
            .filter(|other| other.receipt == obligation.receipt)
            .map(|other| &other.target)
            .collect::<Vec<_>>();
        let supplemental_pending = obligation.receipt.kind.to_storage()
            == waddle_xmpp::ingress::IngressEffectKind::RouteDirect.storage_tag()
            && targets
                .iter()
                .all(|target| matches!(target, DispatchTarget::Resource(_)));
        registrations.push(ExpectedRegistration {
            receipt: &obligation.receipt,
            targets,
            supplemental_pending,
        });
    }
    registrations
}

fn stored_registration_params(
    key: MessageKey,
    archive: &BareJid,
    receipt: &EffectReceiptKey,
) -> Vec<crate::db::Value> {
    crate::db_params![
        archive.to_string(),
        key.to_storage().to_string(),
        receipt.kind.to_storage(),
        receipt.semantic_identity_hash.to_vec()
    ]
}

/// The target a stored registration row records, or `None` for physical
/// custody that a supplemental pin added.
fn stored_target(
    row: &Row,
    ordinal: ArchiveOrdinal,
    supplemental_pending: bool,
) -> Result<Option<DispatchTarget>, IngressUowError> {
    let position: i64 = row.get(0)?;
    let resource: String = row.get(1)?;
    let pending: String = row.get(2)?;
    if position != ordinal.to_storage() {
        return Err(IngressUowError::EffectIntentConflict);
    }
    if !pending.is_empty() {
        if supplemental_pending {
            return Ok(None);
        }
        return Ok(Some(DispatchTarget::Pending(PendingRowId::new(pending))));
    }
    if resource.is_empty() {
        return Ok(Some(DispatchTarget::ArchiveWide));
    }
    Ok(Some(DispatchTarget::Resource(resource.parse().map_err(
        |_| IngressUowError::InvalidStoredDeliveryResource,
    )?)))
}

/// A retry may reorder a receipt's target set but cannot expand or replace it.
fn verify_stored_targets(
    stored: &[DispatchTarget],
    expected: &[&DispatchTarget],
) -> Result<(), IngressUowError> {
    if !stored.is_empty()
        && (stored.iter().any(|target| !expected.contains(&target))
            || expected.iter().any(|target| !stored.contains(target)))
    {
        return Err(IngressUowError::EffectIntentConflict);
    }
    Ok(())
}

/// A receipt's frozen audience is immutable, including the distinction between
/// an opaque wildcard and a particular pending row. Supply its complete target
/// set in one call; a retry may reorder that set but cannot expand or replace it.
async fn validate_registration(
    tx: &mut IngressUowTransaction<'_>,
    key: MessageKey,
    archive: &BareJid,
    ordinal: ArchiveOrdinal,
    obligations: &[ArchiveDispatchObligation],
) -> Result<(), IngressUowError> {
    let transaction = tx.transaction_mut();
    for expected in expected_registrations(obligations) {
        let mut rows = transaction
            .query(
                STORED_REGISTRATION_SQL,
                stored_registration_params(key, archive, expected.receipt),
            )
            .await?;
        let mut stored = Vec::new();
        while let Some(row) = rows.next().await? {
            stored.extend(stored_target(&row, ordinal, expected.supplemental_pending)?);
        }
        verify_stored_targets(&stored, &expected.targets)?;
    }
    Ok(())
}

/// [`validate_registration`] inside a synchronous write closure.
fn validate_registration_in_write(
    tx: &mut WriteTransaction<'_, '_>,
    key: MessageKey,
    archive: &BareJid,
    ordinal: ArchiveOrdinal,
    obligations: &[ArchiveDispatchObligation],
) -> Result<(), IngressUowError> {
    for expected in expected_registrations(obligations) {
        let mut rows = tx.query(
            STORED_REGISTRATION_SQL,
            stored_registration_params(key, archive, expected.receipt),
        )?;
        let mut stored = Vec::new();
        while let Some(row) = rows.next_row() {
            stored.extend(stored_target(&row, ordinal, expected.supplemental_pending)?);
        }
        verify_stored_targets(&stored, &expected.targets)?;
    }
    Ok(())
}

// Resource progress proves only that resource; a wildcard must await the
// aggregate receipt. Archive retention cannot remove this independent index.
macro_rules! predecessors_sql {
    ($holder_lost:literal) => {
        concat!(
            "
SELECT CAST(p.message_key AS TEXT), p.archive_seq, p.pending_row_id,
    CASE WHEN EXISTS (SELECT 1 FROM ingress_effect_receipts r WHERE r.message_key = p.message_key
        AND r.kind = p.kind AND r.semantic_identity_hash = p.semantic_identity_hash) THEN 1 ELSE 0 END
FROM ingress_archive_dispatch p
WHERE p.archive_jid = ? AND p.archive_seq < ?
    AND (? = '' OR p.resource = '' OR p.resource = ?)
    AND (p.pending_row_id <> '' OR NOT EXISTS (SELECT 1 FROM ingress_effect_receipts r
        WHERE r.message_key = p.message_key AND r.kind = p.kind AND r.semantic_identity_hash = p.semantic_identity_hash))
    AND NOT EXISTS (SELECT 1 FROM ingress_delivery_receipts r
        WHERE p.resource <> '' AND r.message_key = p.message_key AND r.kind = p.kind
            AND r.semantic_identity_hash = p.semantic_identity_hash AND r.resource = p.resource)
    AND NOT EXISTS (SELECT 1 FROM ingress_carbon_receipts r
        WHERE p.resource <> '' AND r.message_key = p.message_key AND r.kind = p.kind
            AND r.semantic_identity_hash = p.semantic_identity_hash AND r.recipient = p.resource)
",
            $holder_lost,
            "ORDER BY p.archive_seq, p.message_key"
        )
    };
}

const PREDECESSORS: &str = predecessors_sql!("");

fn decode_message(stored: &str) -> Result<MessageKey, IngressUowError> {
    stored
        .parse()
        .map(MessageKey::from_storage)
        .map_err(|_| IngressSubstrateError::InvalidStoredMessageKey.into())
}

struct DispatchPosition {
    archive: BareJid,
    ordinal: ArchiveOrdinal,
    resource: Option<FullJid>,
}

fn decode_position(row: &Row) -> Result<DispatchPosition, IngressUowError> {
    let archive: String = row.get(0)?;
    let ordinal: i64 = row.get(1)?;
    let resource: String = row.get(2)?;
    Ok(DispatchPosition {
        archive: archive
            .parse()
            .map_err(|_| IngressUowError::InvalidStoredDeliveryResource)?,
        ordinal: ArchiveOrdinal::from_storage(ordinal)
            .map_err(|_| IngressUowError::EffectIntentConflict)?,
        resource: if resource.is_empty() {
            None
        } else {
            Some(
                resource
                    .parse()
                    .map_err(|_| IngressUowError::InvalidStoredDeliveryResource)?,
            )
        },
    })
}

async fn predecessors(
    tx: &mut IngressUowTransaction<'_>,
    key: MessageKey,
    receipt: &EffectReceiptKey,
    resource: Option<&FullJid>,
    stream: Option<&waddle_xmpp::pending_delivery::SmSessionId>,
) -> Result<DispatchReadiness, IngressUowError> {
    let _transaction = tx.transaction_mut();
    let query = "SELECT DISTINCT archive_jid, archive_seq, resource FROM ingress_archive_dispatch WHERE message_key = ? AND kind = ? AND semantic_identity_hash = ? AND (? = '' OR resource = '' OR resource = ?)";
    let target = resource.map(ToString::to_string).unwrap_or_default();
    let mut rows = tx
        .transaction_mut()
        .query(
            query,
            crate::db_params![
                key.to_storage().to_string(),
                receipt.kind.to_storage(),
                receipt.semantic_identity_hash.to_vec(),
                target.clone(),
                target
            ],
        )
        .await?;
    let mut positions = Vec::new();
    while let Some(row) = rows.next().await? {
        positions.push(decode_position(&row)?);
    }
    drop(rows);
    positions_ready(tx, positions, stream).await
}

async fn positions_ready(
    tx: &mut IngressUowTransaction<'_>,
    positions: Vec<DispatchPosition>,
    stream: Option<&waddle_xmpp::pending_delivery::SmSessionId>,
) -> Result<DispatchReadiness, IngressUowError> {
    let has_pending_store = !positions.is_empty() && pending_store_exists(tx).await?;
    let mut blocked = false;
    let mut blockers = Vec::new();
    for position in positions {
        for key in recorded_predecessors(tx, &position, stream).await? {
            blocked = true;
            if !blockers.contains(&key) {
                blockers.push(key);
            }
        }
        if has_pending_store && pending_predecessor(tx, &position, stream).await? {
            blocked = true;
        }
    }
    Ok(if blocked {
        DispatchReadiness::Blocked(blockers)
    } else {
        DispatchReadiness::Ready
    })
}

async fn recorded_predecessors(
    tx: &mut IngressUowTransaction<'_>,
    position: &DispatchPosition,
    stream: Option<&waddle_xmpp::pending_delivery::SmSessionId>,
) -> Result<Vec<MessageKey>, IngressUowError> {
    let target = position
        .resource
        .as_ref()
        .map(ToString::to_string)
        .unwrap_or_default();
    let predecessors = PREDECESSORS;
    let mut candidates = Vec::new();
    let transaction = tx.transaction_mut();
    {
        let mut rows = transaction
            .query(
                predecessors,
                crate::db_params![
                    position.archive.to_string(),
                    position.ordinal.to_storage(),
                    target.clone(),
                    target
                ],
            )
            .await?;
        while let Some(row) = rows.next().await? {
            let stored: String = row.get(0)?;
            let pending: String = row.get(2)?;
            let receipted: i64 = row.get(3)?;
            candidates.push((
                decode_message(&stored)?,
                if pending.is_empty() {
                    None
                } else {
                    Some(PendingRowId::new(pending))
                },
                receipted != 0,
            ));
        }
    }
    let mut blockers = Vec::new();
    for (key, pending, receipted) in candidates {
        if let Some(pending) = pending.filter(|_| receipted) {
            let mut rows = tx
                .transaction_mut()
                .query(
                    "SELECT row_id FROM pending_delivery WHERE row_id = ? AND NOT (COALESCE(flushed_in_session = NULLIF(?, ''), FALSE) AND outbound_sequence IS NOT NULL)",
                    crate::db_params![pending.as_str(), stream.map(|stream| stream.as_str()).unwrap_or("")],
                )
                .await?;
            if rows.next().await?.is_none() {
                continue;
            }
        }
        if !blockers.contains(&key) {
            blockers.push(key);
        }
    }
    Ok(blockers)
}

// Match the row the archive resolver actually replays: newest UID or stanza-id
// match. Removed pointers have no remaining archive position and are discarded
// by the existing materializer.
const PENDING_ORDINAL: &str = "(SELECT MAX(archive_seq) FROM mam_messages m WHERE m.room_jid = p.archive_stanza_by AND (m.id = p.archive_stanza_id OR m.stanza_id = p.archive_stanza_id))";

async fn pending_store_exists(tx: &mut IngressUowTransaction<'_>) -> Result<bool, IngressUowError> {
    let query = "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'pending_delivery'";
    let mut rows = tx.transaction_mut().query(query, ()).await?;
    Ok(rows.next().await?.is_some())
}

async fn pending_predecessor(
    tx: &mut IngressUowTransaction<'_>,
    position: &DispatchPosition,
    stream: Option<&waddle_xmpp::pending_delivery::SmSessionId>,
) -> Result<bool, IngressUowError> {
    let recipient = position
        .resource
        .as_ref()
        .map(|target| target.to_bare().to_string())
        .unwrap_or_default();
    let query = format!(
        "SELECT p.row_id FROM pending_delivery p WHERE p.payload_kind = 'archived' AND p.archive_stanza_by = ? AND (? = '' OR p.recipient_jid = ?) AND {PENDING_ORDINAL} < ? AND NOT (COALESCE(p.flushed_in_session = NULLIF(?, ''), FALSE) AND p.outbound_sequence IS NOT NULL) LIMIT 1"
    );
    let mut rows = tx
        .transaction_mut()
        .query(
            &query,
            crate::db_params![
                position.archive.to_string(),
                recipient.clone(),
                recipient,
                position.ordinal.to_storage(),
                stream.map(|stream| stream.as_str()).unwrap_or("")
            ],
        )
        .await?;
    Ok(rows.next().await?.is_some())
}

async fn resource_completed(
    tx: &mut IngressUowTransaction<'_>,
    key: MessageKey,
    receipt: &EffectReceiptKey,
    resource: &FullJid,
) -> Result<bool, IngressUowError> {
    let _transaction = tx.transaction_mut();
    let query = "SELECT resource FROM ingress_delivery_receipts WHERE message_key = ? AND kind = ? AND semantic_identity_hash = ? AND resource = ? UNION ALL SELECT recipient FROM ingress_carbon_receipts WHERE message_key = ? AND kind = ? AND semantic_identity_hash = ? AND recipient = ? LIMIT 1";
    let mut rows = tx
        .transaction_mut()
        .query(
            query,
            crate::db_params![
                key.to_storage().to_string(),
                receipt.kind.to_storage(),
                receipt.semantic_identity_hash.to_vec(),
                resource.to_string(),
                key.to_storage().to_string(),
                receipt.kind.to_storage(),
                receipt.semantic_identity_hash.to_vec(),
                resource.to_string()
            ],
        )
        .await?;
    Ok(rows.next().await?.is_some())
}

#[cfg(test)]
#[path = "archive_dispatch_tests.rs"]
mod tests;
