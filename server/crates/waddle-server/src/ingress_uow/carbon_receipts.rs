//! Per-resource completion beneath a recorded remote carbon obligation.
use crate::db::{Database, Row, Rows, WriteTransaction};
use crate::ingress_substrate::MessageEnvelope;
use jid::FullJid;
use waddle_xmpp::ingress::{IngressEffectIntent, MessageKey};

use super::IngressUnitOfWork;
use super::{CanonicalMessageRepository, IngressUowError, Settle};
use crate::ingress::decision::EffectReceiptKey;

pub(crate) struct CarbonReceiptRepository;

/// Both clauses of the send-attempt freshness test: the message key
/// placeholder and the database clock in milliseconds.
const KEY: &str = "?";
const CLOCK: &str = "CAST((julianday('now') - 2440587.5) * 86400000 AS INTEGER)";

fn attempted_sql() -> String {
    format!(
        "SELECT recipient FROM ingress_send_attempts WHERE message_key = {KEY} AND kind = ? AND semantic_identity_hash = ? AND (state = 2 OR expires_at_ms > {CLOCK}) UNION SELECT resource FROM sm_ingress_appends WHERE message_key = ? AND receipt_kind = ? AND semantic_identity_hash = ? UNION SELECT recipient FROM ingress_carbon_receipts WHERE message_key = {KEY} AND kind = ? AND semantic_identity_hash = ?"
    )
}

fn pending_attempts_sql() -> String {
    format!(
        "SELECT recipient FROM ingress_send_attempts WHERE message_key = {KEY} AND kind = ? AND semantic_identity_hash = ? AND (state IN (0, 1) AND expires_at_ms > {CLOCK})"
    )
}

const AUTHORITY_SQL: &str = "SELECT kind, semantic_identity_hash, payload_version, payload FROM ingress_effect_intents WHERE message_key = ?";
const LOAD_SQL: &str = "SELECT recipient FROM ingress_carbon_receipts WHERE message_key = ? AND kind = ? AND semantic_identity_hash = ? ORDER BY recipient";
const RECORD_SQL: &str = "INSERT INTO ingress_carbon_receipts (message_key, kind, semantic_identity_hash, recipient) VALUES (?, ?, ?, ?) ON CONFLICT DO NOTHING";

/// The message and receipt identity that scope every query of a carbon
/// obligation.
fn receipt_params(message: MessageKey, receipt: &EffectReceiptKey) -> Vec<crate::db::Value> {
    crate::db_params![
        message.to_storage().to_string(),
        receipt.kind.to_storage(),
        receipt.semantic_identity_hash.to_vec()
    ]
}

fn attempted_params(message: MessageKey, receipt: &EffectReceiptKey) -> Vec<crate::db::Value> {
    // Each of the three sources scopes by the same message and receipt.
    (0..3)
        .flat_map(|_| receipt_params(message, receipt))
        .collect()
}

/// The resource each remaining row of `rows` names.
fn recipients_of(mut rows: Rows) -> Result<Vec<FullJid>, IngressUowError> {
    let mut recipients = Vec::new();
    while let Some(row) = rows.next_row() {
        recipients.push(decode_recipient(&row)?);
    }
    Ok(recipients)
}

fn decode_recipient(row: &Row) -> Result<FullJid, IngressUowError> {
    let recipient: String = row.get(0)?;
    recipient
        .parse()
        .map_err(|_| IngressUowError::InvalidStoredCarbonRecipient)
}

/// One recorded intent of the carbon authority, checked against its hash.
fn decode_authority_intent(row: &Row) -> Result<IngressEffectIntent, IngressUowError> {
    let kind =
        i32::try_from(row.get::<i64>(0)?).map_err(|_| IngressUowError::EffectIntentConflict)?;
    let hash: Vec<u8> = row.get(1)?;
    let version: i64 = row.get(2)?;
    let payload: Vec<u8> = row.get(3)?;
    if version != 1 {
        return Err(IngressUowError::EffectIntentConflict);
    }
    let intent = IngressEffectIntent::decode_v1(kind, &payload)?;
    if hash.as_slice() != crate::ingress::receipt_key(&intent)?.semantic_identity_hash {
        return Err(IngressUowError::EffectIntentConflict);
    }
    Ok(intent)
}

impl CarbonReceiptRepository {
    /// A lost owner reply must not erase a resource merely because its socket
    /// disappeared. Include unresolved starts and durable acceptance evidence.
    pub(crate) async fn attempted_resources(
        db: &Database,
        message: MessageKey,
        receipt: &EffectReceiptKey,
    ) -> Result<Vec<FullJid>, IngressUowError> {
        let receipt = receipt.clone();
        db.write(move |tx| {
            recipients_of(tx.query(&attempted_sql(), attempted_params(message, &receipt))?)
        })
        .await
    }

    /// Read immutable canonical carbon authority in one transaction.
    pub(crate) async fn load_authority(
        db: &Database,
        message: MessageKey,
    ) -> Result<(MessageEnvelope, Vec<IngressEffectIntent>), IngressUowError> {
        db.write(move |tx| {
            let envelope = crate::ingress_substrate::load_envelope_in_write(tx, message)?
                .ok_or(IngressUowError::EffectIntentMessageMissing)?;
            let mut rows = tx.query(
                AUTHORITY_SQL,
                crate::db_params![message.to_storage().to_string()],
            )?;
            let mut intents = Vec::new();
            while let Some(row) = rows.next_row() {
                intents.push(decode_authority_intent(&row)?);
            }
            Ok((envelope, intents))
        })
        .await
    }

    pub(crate) async fn load(
        uow: &IngressUnitOfWork,
        message: MessageKey,
        receipt: &EffectReceiptKey,
    ) -> Result<Vec<FullJid>, IngressUowError> {
        let receipt = receipt.clone();
        uow.write_command_default(move |write| {
            let rows = write
                .transaction_mut()
                .query(LOAD_SQL, receipt_params(message, &receipt))?;
            Ok(Settle::Commit(recipients_of(rows)?))
        })
        .await
    }

    pub(crate) async fn record(
        uow: &IngressUnitOfWork,
        message: MessageKey,
        receipt: &EffectReceiptKey,
        recipients: &[FullJid],
    ) -> Result<(), IngressUowError> {
        Self::record_progress(uow, message, receipt, recipients, false).await?;
        Ok(())
    }

    /// Serialize aggregate completion with every resource's start transition.
    /// A concurrent or vanished ambiguous target must keep the fanout pending.
    pub(crate) async fn record_progress(
        uow: &IngressUnitOfWork,
        message: MessageKey,
        receipt: &EffectReceiptKey,
        recipients: &[FullJid],
        complete: bool,
    ) -> Result<bool, IngressUowError> {
        let receipt = receipt.clone();
        let recipients = recipients.to_vec();
        uow.write_command_default(move |write| {
            let tx = write.transaction_mut();
            if !CanonicalMessageRepository::lock_in_write(tx, message)? {
                return Err(IngressUowError::EffectIntentMessageMissing);
            }
            for recipient in &recipients {
                let mut params = receipt_params(message, &receipt);
                params.push(recipient.to_string().into());
                tx.execute(RECORD_SQL, params)?;
            }
            let settled = !complete || settle_in_write(tx, message, &receipt)?;
            Ok(Settle::Commit(settled))
        })
        .await
    }
}

/// Complete the fanout's aggregate receipt unless a send is still in flight
/// without custody or a resource receipt; the answer is whether it settled.
fn settle_in_write(
    tx: &mut WriteTransaction<'_, '_>,
    message: MessageKey,
    receipt: &EffectReceiptKey,
) -> Result<bool, IngressUowError> {
    let pending =
        recipients_of(tx.query(&pending_attempts_sql(), receipt_params(message, receipt))?)?;
    for recipient in pending {
        let obligation = super::SendObligation {
            message,
            receipt: receipt.clone(),
            recipient,
        };
        if !super::SendAttemptRepository::has_custody_in_write(tx, &obligation)?
            && !super::SendAttemptRepository::has_resource_receipt_in_write(tx, &obligation)?
        {
            return Ok(false);
        }
    }
    super::EffectReceiptRepository::record_receipt_in_write(
        tx,
        message,
        receipt.kind,
        &receipt.semantic_identity_hash,
    )?;
    Ok(true)
}
