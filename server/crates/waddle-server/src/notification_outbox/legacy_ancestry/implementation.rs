//! Implementation behind the parent module facade.

use super::quarantine;
use super::Uuid;
use super::WriteTransaction;
use super::{
    build_waddle_context, decode_candidate, BareJid, Database, Element, Jid, NotificationCandidate,
    NotificationClass, NotificationOutboxError, NotificationOutboxStore, NotificationThreadId, Row,
    StanzaId, SuppressedReason, STATUS_FAILED, STATUS_IN_PROGRESS, STATUS_PUBLISHED, STATUS_QUEUED,
};
use super::{run_with_retry, EffectDescendantRepository, IngressUowError};
use super::{Digest, Sha256};
use super::{IngressEffectIntent, MessageKey, NotificationActivityMutation};

pub(in crate::notification_outbox::legacy_ancestry) const PAGE: i64 = 64;

#[derive(Clone, Copy)]
pub(in crate::notification_outbox::legacy_ancestry) enum AdoptionPhase {
    QuarantinePreflight,
    Ancestry,
}

#[derive(Clone)]
pub(in crate::notification_outbox::legacy_ancestry) struct Recorded {
    pub(in crate::notification_outbox::legacy_ancestry) message: MessageKey,
    pub(in crate::notification_outbox::legacy_ancestry) kind: i32,
    pub(in crate::notification_outbox::legacy_ancestry) hash: Vec<u8>,
    pub(in crate::notification_outbox::legacy_ancestry) intent: IngressEffectIntent,
}

pub(in crate::notification_outbox::legacy_ancestry) enum CandidateBridge {
    Unmatched,
    Pending,
    Established,
}

pub(in crate::notification_outbox::legacy_ancestry) struct LegacyCandidate {
    pub(in crate::notification_outbox::legacy_ancestry) candidate: NotificationCandidate,
    pub(in crate::notification_outbox::legacy_ancestry) created_at_ms: i64,
    pub(in crate::notification_outbox::legacy_ancestry) outboxed: bool,
    pub(in crate::notification_outbox::legacy_ancestry) suppressed: bool,
}

impl NotificationOutboxStore {
    /// Run after schema/identity adoption and before starting ingress GC. Each
    /// page and mutation is bounded; interrupted pending handoffs resume on the
    /// next startup. Settled bridges are never associated with newer jobs.
    pub(crate) async fn adopt_legacy_ancestry(&self) -> Result<(), NotificationOutboxError> {
        self.adopt_legacy_ancestry_phase(AdoptionPhase::Ancestry)
            .await
    }

    /// Preserve malformed audit values before a CHECK rebuild can reject them.
    pub(in crate::notification_outbox) async fn quarantine_legacy_candidates_before_checks(
        &self,
    ) -> Result<(), NotificationOutboxError> {
        self.adopt_legacy_ancestry_phase(AdoptionPhase::QuarantinePreflight)
            .await
    }

    pub(in crate::notification_outbox::legacy_ancestry) async fn adopt_legacy_ancestry_phase(
        &self,
        phase: AdoptionPhase,
    ) -> Result<(), NotificationOutboxError> {
        if !has_table(&self.db, "ingress_effect_descendants").await? {
            return Ok(());
        }
        let mut cursor: Option<(MessageKey, i32, Vec<u8>)> = None;
        loop {
            let recorded = load_page(&self.db, cursor.as_ref()).await?;
            if recorded.is_empty() {
                return Ok(());
            }
            for row in &recorded {
                self.adopt_recorded(row, phase).await?;
            }
            let last = recorded
                .last()
                .ok_or(IngressUowError::EffectIntentConflict)?;
            cursor = Some((last.message, last.kind, last.hash.clone()));
        }
    }

    pub(in crate::notification_outbox::legacy_ancestry) async fn adopt_recorded(
        &self,
        recorded: &Recorded,
        phase: AdoptionPhase,
    ) -> Result<(), NotificationOutboxError> {
        let rows = run_with_retry(5, || self.recorded_candidate_rows(recorded))
            .await
            .map_err(|error| error.last_error)?;
        let mut candidates = Vec::new();
        let mut malformed = Vec::new();
        for row in rows {
            let suppressed: Option<String> = row.get(18)?;
            let invalid_audit = suppressed
                .as_deref()
                .is_some_and(|reason| SuppressedReason::from_db_value(reason).is_err());
            let quarantined = row.get::<Option<i64>>(19)?.is_some();
            let candidate = match decode_candidate(&row) {
                Ok(candidate) if !invalid_audit && !quarantined => candidate,
                Ok(_) => {
                    malformed.push(row);
                    continue;
                }
                Err(error) if quarantine::is_candidate_data_error(&error) => {
                    malformed.push(row);
                    continue;
                }
                Err(error) => return Err(error),
            };
            candidates.push(LegacyCandidate {
                candidate,
                created_at_ms: row.get(20)?,
                outboxed: row.get::<Option<i64>>(17)?.is_some(),
                suppressed: suppressed.is_some(),
            });
        }
        for row in malformed {
            run_with_retry(5, || self.quarantine_recorded_candidate(recorded, &row))
                .await
                .map_err(|error| error.last_error)?;
        }
        if matches!(phase, AdoptionPhase::QuarantinePreflight) {
            return Ok(());
        }
        for candidate in candidates {
            let active = run_with_retry(5, || self.attach_legacy_candidate(recorded, &candidate))
                .await
                .map_err(|error| error.last_error)?;
            match active {
                CandidateBridge::Pending if candidate.outboxed && !candidate.suppressed => {
                    self.adopt_jobs(recorded, &candidate.candidate, candidate.created_at_ms)
                        .await?
                }
                CandidateBridge::Established => {
                    self.reconcile_existing_jobs(
                        recorded,
                        &candidate.candidate,
                        candidate.created_at_ms,
                    )
                    .await?
                }
                _ => {}
            }
        }
        Ok(())
    }

    pub(in crate::notification_outbox::legacy_ancestry) async fn recorded_candidate_rows(
        &self,
        recorded: &Recorded,
    ) -> Result<Vec<Row>, IngressUowError> {
        let Some((owner, conversation, archive)) = target(&recorded.intent) else {
            return Ok(Vec::new());
        };
        let (owner, conversation, archive) =
            (owner.clone(), conversation.clone(), archive.id.clone());
        let recorded = recorded.clone();
        write_bounded(&self.db, move |tx| {
            if !quarantine::lock_scanned_parent(tx, &recorded)? {
                return Ok(Vec::new());
            }
            let conversation = if matches!(
                &recorded.intent,
                IngressEffectIntent::GroupchatNotificationRecovery { .. }
            ) {
                conversation
            } else {
                let envelope = crate::ingress_substrate::load_envelope_in_write(tx, recorded.message)?
                    .ok_or(IngressUowError::EffectIntentConflict)?;
                let message = envelope.message();
                if message.type_ == xmpp_parsers::message::MessageType::Groupchat {
                    conversation
                } else {
                    // Historical offline capture names the recipient as conversation;
                    // DM candidate identity uses the frozen sender's bare JID instead.
                    message
                        .from
                        .as_ref()
                        .ok_or(IngressUowError::EffectIntentConflict)?
                        .to_bare()
                }
            };
            let mut rows = tx.query(
                "SELECT recipient_bare_jid,conversation_jid,sender_jid,thread_id,stanza_id_by,stanza_id,class,reason,policy_error_count,noping,no_store,no_permanent_store,last_message_body,reaction,delivery_id,call_sid,call_video,outboxed_at_ms,suppressed_reason,quarantined_at_ms,created_at_ms FROM notification_candidates WHERE recipient_bare_jid = ? AND conversation_jid = ? AND stanza_id = ? ORDER BY class LIMIT 16",
                crate::db_params![owner.to_string(), conversation.to_string(), archive],
            )?;
            let mut result = Vec::new();
            while let Some(row) = rows.next_row() {
                result.push(row);
            }
            Ok(result)
        })
        .await
    }

    pub(in crate::notification_outbox::legacy_ancestry) async fn attach_legacy_candidate(
        &self,
        recorded: &Recorded,
        legacy: &LegacyCandidate,
    ) -> Result<CandidateBridge, IngressUowError> {
        let id = legacy
            .candidate
            .delivery_id
            .ok_or(IngressUowError::EffectIntentConflict)?;
        let recorded = recorded.clone();
        let candidate = legacy.candidate.clone();
        let suppressed = legacy.suppressed;
        write_bounded(&self.db, move |tx| {
            if !quarantine::lock_scanned_parent(tx, &recorded)?
                || !Self::lock_unquarantined_candidate_in_write(tx, &candidate)?
                || !source_matches(tx, &recorded, &candidate)?
            {
                return Ok(CandidateBridge::Unmatched);
            }
            let settled = tx
                .query_one(
                    "SELECT settled_at IS NOT NULL FROM ingress_effect_descendants WHERE message_key = ? AND kind = ? AND semantic_identity_hash = ? AND descendant_key = ?",
                    crate::db_params![
                        recorded.message.to_storage().to_string(),
                        recorded.kind,
                        recorded.hash.clone(),
                        id.to_string()
                    ],
                )?
                .map(|row| row.get::<bool>(0))
                .transpose()?
                .unwrap_or(false);
            if settled {
                return Ok(CandidateBridge::Established);
            }
            EffectDescendantRepository::attach_raw_in_write(
                tx,
                recorded.message,
                &recorded.intent.semantic_key(),
                id,
            )?;
            if suppressed {
                EffectDescendantRepository::settle_all_raw_in_write(tx, id, chrono::Utc::now())?;
            }
            Ok(if suppressed {
                CandidateBridge::Established
            } else {
                CandidateBridge::Pending
            })
        })
        .await
    }

    pub(in crate::notification_outbox::legacy_ancestry) async fn reconcile_existing_jobs(
        &self,
        recorded: &Recorded,
        candidate: &NotificationCandidate,
        created_at_ms: i64,
    ) -> Result<(), IngressUowError> {
        let id = candidate
            .delivery_id
            .ok_or(IngressUowError::EffectIntentConflict)?;
        let mut cursor = String::new();
        loop {
            let mut rows = read(&self.db, "SELECT job_id FROM notification_outbox_lineage WHERE candidate_delivery_id = ? AND settled_at_ms IS NULL AND job_id > ? ORDER BY job_id LIMIT ?", crate::db_params![id.to_string(), &cursor, PAGE]).await?;
            let mut jobs = Vec::new();
            while let Some(row) = rows.next().await? {
                let raw: String = row.get(0)?;
                jobs.push(
                    Uuid::parse_str(&raw).map_err(|_| IngressUowError::EffectIntentConflict)?,
                );
            }
            if jobs.is_empty() {
                return Ok(());
            }
            for job in &jobs {
                run_with_retry(5, || {
                    self.adopt_job(recorded, candidate, created_at_ms, *job, false)
                })
                .await
                .map_err(|error| error.last_error)?;
            }
            cursor = jobs
                .last()
                .ok_or(IngressUowError::EffectIntentConflict)?
                .to_string();
        }
    }

    pub(in crate::notification_outbox::legacy_ancestry) async fn adopt_jobs(
        &self,
        recorded: &Recorded,
        candidate: &NotificationCandidate,
        created_at_ms: i64,
    ) -> Result<(), IngressUowError> {
        let mut cursor = String::new();
        let mut found = false;
        let mut ambiguous = false;
        loop {
            let Some(page) = self
                .scan_job_page(recorded, candidate, cursor, ambiguous, created_at_ms)
                .await?
            else {
                return Ok(());
            };
            cursor = page.cursor;
            ambiguous = page.ambiguous;
            if !page.scanned {
                break;
            }
            for (job, require_context_match) in page.jobs {
                let adopted = run_with_retry(5, || {
                    self.adopt_job(
                        recorded,
                        candidate,
                        created_at_ms,
                        job,
                        require_context_match,
                    )
                })
                .await
                .map_err(|error| error.last_error)?;
                found |= adopted;
                ambiguous |= !adopted;
            }
        }
        // Unknown fanout remains on the candidate even after known children settle.
        // A partial reconstruction cannot discharge missing/coalesced history.
        if found || ambiguous {
            run_with_retry(5, || {
                self.settle_candidate_after_fanout(recorded, candidate, found, ambiguous)
            })
            .await
            .map_err(|error| error.last_error)?;
        }
        Ok(())
    }

    /// One bounded page of outbox jobs for the candidate's conversation, or
    /// `None` when the candidate or its parent is no longer eligible.
    async fn scan_job_page(
        &self,
        recorded: &Recorded,
        candidate: &NotificationCandidate,
        mut cursor: String,
        mut ambiguous: bool,
        created_at_ms: i64,
    ) -> Result<Option<JobPage>, IngressUowError> {
        let candidate_id = candidate
            .delivery_id
            .ok_or(IngressUowError::EffectIntentConflict)?;
        let (recorded, candidate) = (recorded.clone(), candidate.clone());
        write_bounded(&self.db, move |tx| {
            if !quarantine::lock_scanned_parent(tx, &recorded)?
                || !Self::lock_unquarantined_candidate_in_write(tx, &candidate)?
            {
                return Ok(None);
            }
            let mut rows = tx.query(
                "SELECT job_id,context_xml,sender_jid,EXISTS(SELECT 1 FROM notification_outbox_lineage l WHERE l.candidate_delivery_id = ? AND l.job_id = notification_outbox.job_id) FROM notification_outbox WHERE recipient_bare_jid = ? AND conversation_jid = ? AND thread_id = ? AND class = ? AND job_id > ? ORDER BY job_id LIMIT ?",
                crate::db_params![candidate_id.to_string(),candidate.recipient_bare_jid.to_string(),candidate.conversation_jid.to_string(),candidate.thread_id.as_str(),candidate.class.as_db_value(),&cursor,PAGE],
            )?;
            let mut jobs = Vec::new();
            let mut scanned = false;
            while let Some(row) = rows.next_row() {
                let raw: String = row.get(0)?;
                cursor.clone_from(&raw);
                scanned = true;
                let recorded_lineage: bool = row.get(3)?;
                let context: String = row.get(1)?;
                let sender: Option<String> = row.get(2)?;
                if recorded_lineage
                    || legacy_context_matches(&candidate, created_at_ms, &context, sender.as_deref())
                {
                    match Uuid::parse_str(&raw) {
                        Ok(job) => jobs.push((job, !recorded_lineage)),
                        Err(_) => ambiguous = true,
                    }
                } else {
                    // A different latest context can also hide this candidate in
                    // older coalesced fanout. It proves neither inclusion nor absence.
                    ambiguous = true;
                }
            }
            if ambiguous {
                retain_legacy_fanout_gap(tx, &recorded)?;
            }
            Ok(Some(JobPage {
                jobs,
                scanned,
                ambiguous,
                cursor,
            }))
        })
        .await
    }

    async fn settle_candidate_after_fanout(
        &self,
        recorded: &Recorded,
        candidate: &NotificationCandidate,
        found: bool,
        ambiguous: bool,
    ) -> Result<(), IngressUowError> {
        let id = candidate
            .delivery_id
            .ok_or(IngressUowError::EffectIntentConflict)?;
        let (recorded, candidate) = (recorded.clone(), candidate.clone());
        write_bounded(&self.db, move |tx| {
            if !quarantine::lock_scanned_parent(tx, &recorded)?
                || !Self::lock_unquarantined_candidate_in_write(tx, &candidate)?
            {
                return Ok(());
            }
            let gap = legacy_fanout_gap_key(&recorded);
            if ambiguous {
                // Persist the observation: later pruning cannot turn an
                // unknown target into evidence that the fanout was complete.
                EffectDescendantRepository::attach_raw_in_write(
                    tx,
                    recorded.message,
                    &recorded.intent.semantic_key(),
                    gap,
                )?;
            }
            let gap_pending = tx
                .query_one(
                    "SELECT 1 FROM ingress_effect_descendants WHERE message_key = ? AND descendant_key = ? AND settled_at IS NULL",
                    crate::db_params![recorded.message.to_storage().to_string(), gap.to_string()],
                )?
                .is_some();
            if found && !ambiguous && !gap_pending {
                EffectDescendantRepository::settle_all_raw_in_write(tx, id, chrono::Utc::now())?;
            }
            Ok(())
        })
        .await
    }

    pub(in crate::notification_outbox::legacy_ancestry) async fn adopt_job(
        &self,
        recorded: &Recorded,
        candidate: &NotificationCandidate,
        created_at_ms: i64,
        job: Uuid,
        require_context_match: bool,
    ) -> Result<bool, IngressUowError> {
        let candidate_id = candidate
            .delivery_id
            .ok_or(IngressUowError::EffectIntentConflict)?;
        let (recorded, candidate) = (recorded.clone(), candidate.clone());
        write_bounded(&self.db, move |tx| {
            if !quarantine::lock_scanned_parent(tx, &recorded)?
                || !Self::lock_unquarantined_candidate_in_write(tx, &candidate)?
            {
                return Ok(false);
            }
            let Some(row) = tx.query_one(
                "SELECT status,push_service_jid,node,context_xml,sender_jid FROM notification_outbox WHERE job_id = ?",
                crate::db_params![job.to_string()],
            )?
            else {
                retain_legacy_fanout_gap(tx, &recorded)?;
                return Ok(false);
            };
            if require_context_match {
                let context: String = row.get(3)?;
                let sender: Option<String> = row.get(4)?;
                if !legacy_context_matches(&candidate, created_at_ms, &context, sender.as_deref()) {
                    retain_legacy_fanout_gap(tx, &recorded)?;
                    return Ok(false);
                }
            }
            let status: String = row.get(0)?;
            let service: String = row.get(1)?;
            let node: String = row.get(2)?;
            if !matches!(
                status.as_str(),
                STATUS_QUEUED | STATUS_IN_PROGRESS | STATUS_PUBLISHED | STATUS_FAILED
            ) {
                return Err(IngressUowError::EffectIntentConflict);
            }
            // Only a durable provider completion is proof. A Published outbox
            // records PubSub acceptance, and a generic Failed row can be a legacy
            // retry cap after an unknown outcome; neither proves provider success.
            let provider_done = has_table_in_write(tx, "push_publish_jobs")?
                && tx
                    .query_one(
                        "SELECT 1 FROM push_publish_jobs WHERE item_id = ? AND owner_bare_jid = ? AND node = ? AND push_service_jid = ? AND status = 'published' AND acceptance_scope IN ('legacy', 'canonical') LIMIT 1",
                        crate::db_params![job.to_string(),candidate.recipient_bare_jid.to_string(),node,service],
                    )?
                    .is_some();
            EffectDescendantRepository::attach_raw_in_write(
                tx,
                recorded.message,
                &recorded.intent.semantic_key(),
                job,
            )?;
            tx.execute("INSERT INTO notification_outbox_lineage(candidate_delivery_id,job_id) VALUES(?,?) ON CONFLICT DO NOTHING",crate::db_params![candidate_id.to_string(),job.to_string()])?;
            if provider_done {
                // An explicit provider completion discharges the scheduling link.
                tx.execute("UPDATE notification_outbox_lineage SET settled_at_ms = ? WHERE candidate_delivery_id = ? AND job_id = ? AND settled_at_ms IS NULL",crate::db_params![crate::time::now_ms(),candidate_id.to_string(),job.to_string()])?;
                // Foundation's all-parent helper uses NOWAIT acquisitions and aborts
                // this whole transaction if a concurrent ancestor cannot be held.
                EffectDescendantRepository::lock_all_nowait_in_write(tx, job)?;
                EffectDescendantRepository::settle_all_raw_in_write(tx, job, chrono::Utc::now())?;
            }
            Ok(true)
        })
        .await
    }
}

struct JobPage {
    jobs: Vec<(Uuid, bool)>,
    scanned: bool,
    ambiguous: bool,
    cursor: String,
}

pub(in crate::notification_outbox::legacy_ancestry) fn legacy_fanout_gap_key(
    recorded: &Recorded,
) -> Uuid {
    let mut hash = Sha256::new();
    hash.update(b"waddle.legacy-notification-fanout-gap.v1\0");
    hash.update(recorded.message.to_storage().as_bytes());
    hash.update(recorded.kind.to_be_bytes());
    hash.update(&recorded.hash);
    let mut identity = [0; 16];
    identity.copy_from_slice(&hash.finalize()[..16]);
    Uuid::from_bytes(identity)
}

pub(in crate::notification_outbox::legacy_ancestry) fn retain_legacy_fanout_gap(
    tx: &mut WriteTransaction<'_, '_>,
    recorded: &Recorded,
) -> Result<(), IngressUowError> {
    EffectDescendantRepository::attach_raw_in_write(
        tx,
        recorded.message,
        &recorded.intent.semantic_key(),
        legacy_fanout_gap_key(recorded),
    )
}

/// Only the latest exact message can be reconstructed from an old context.
/// Established lineage remains authoritative after later coalescing.
pub(in crate::notification_outbox::legacy_ancestry) fn legacy_context_matches(
    candidate: &NotificationCandidate,
    created_at_ms: i64,
    context: &str,
    sender: Option<&str>,
) -> bool {
    let Some(sender) = sender.and_then(|raw| raw.parse::<Jid>().ok()) else {
        return false;
    };
    let Ok(context) = context.parse::<Element>() else {
        return false;
    };
    sender == candidate.sender_jid && context == build_waddle_context(candidate, created_at_ms)
}

pub(in crate::notification_outbox::legacy_ancestry) fn target(
    intent: &IngressEffectIntent,
) -> Option<(&BareJid, &BareJid, &StanzaId)> {
    match intent {
        IngressEffectIntent::NotificationActivityPreview {
            owner,
            mutation:
                NotificationActivityMutation::NotificationCandidate {
                    conversation,
                    archive_stanza_id,
                    ..
                }
                | NotificationActivityMutation::OfflineDelivery {
                    conversation,
                    archive_stanza_id,
                },
        } => Some((owner, conversation, archive_stanza_id)),
        IngressEffectIntent::GroupchatNotificationRecovery { mutation } => Some((
            &mutation.recipient,
            &mutation.room,
            &mutation.archive_stanza_id,
        )),
        _ => None,
    }
}

pub(in crate::notification_outbox::legacy_ancestry) fn source_matches(
    tx: &mut WriteTransaction<'_, '_>,
    recorded: &Recorded,
    candidate: &NotificationCandidate,
) -> Result<bool, IngressUowError> {
    if let IngressEffectIntent::GroupchatNotificationRecovery { mutation } = &recorded.intent {
        return Ok(mutation.sender == candidate.sender_jid
            && mutation
                .thread_id
                .as_ref()
                .map_or("", |thread| thread.as_str())
                == candidate.thread_id.as_str());
    }
    let envelope = crate::ingress_substrate::load_envelope_in_write(tx, recorded.message)?
        .ok_or(IngressUowError::EffectIntentConflict)?;
    let message = envelope.message();
    if message.from.as_ref() != Some(&candidate.sender_jid) {
        return Ok(false);
    }
    if matches!(
        candidate.class,
        NotificationClass::DirectMessage
            | NotificationClass::DirectMessageMention
            | NotificationClass::Call
            | NotificationClass::MissedCall
    ) {
        if message.type_ == xmpp_parsers::message::MessageType::Groupchat {
            return Ok(false);
        }
        if candidate.sender_jid.to_bare() == candidate.recipient_bare_jid {
            return Err(IngressUowError::EffectIntentConflict);
        }
        let (class, _, call) = super::super::direct_envelope::direct_message_intrinsics(
            message,
            &candidate.recipient_bare_jid,
        );
        // An alternate stored archive authority is not a new-candidate admission.
        // Preserve its stamp; only frozen sender/class/root-thread metadata matches.
        return Ok(class == candidate.class
            && call == candidate.call
            && candidate.thread_id == NotificationThreadId::root());
    }
    Ok(true)
}

/// Run one adoption step as a writer command, bounded on the wait for the
/// writer as the interactive transaction was.
pub(in crate::notification_outbox::legacy_ancestry) async fn write_bounded<T, F>(
    db: &Database,
    command: F,
) -> Result<T, IngressUowError>
where
    T: Send + 'static,
    F: FnOnce(&mut WriteTransaction<'_, '_>) -> Result<T, IngressUowError> + Send + 'static,
{
    crate::ingress_uow::write_within(
        db,
        std::time::Duration::from_millis(100),
        || IngressUowError::Timeout,
        command,
    )
    .await
}

async fn read(
    db: &Database,
    sql: &str,
    params: impl crate::db::IntoParams,
) -> Result<crate::db::Rows, IngressUowError> {
    Ok(db.guard().await?.query(sql, params).await?)
}

const HAS_TABLE_SQL: &str = "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?";

pub(in crate::notification_outbox::legacy_ancestry) async fn has_table(
    db: &Database,
    name: &str,
) -> Result<bool, IngressUowError> {
    Ok(read(db, HAS_TABLE_SQL, crate::db_params![name])
        .await?
        .next()
        .await?
        .is_some())
}

fn has_table_in_write(
    tx: &mut WriteTransaction<'_, '_>,
    name: &str,
) -> Result<bool, IngressUowError> {
    Ok(tx
        .query_one(HAS_TABLE_SQL, crate::db_params![name])?
        .is_some())
}

pub(in crate::notification_outbox::legacy_ancestry) async fn load_page(
    db: &Database,
    cursor: Option<&(MessageKey, i32, Vec<u8>)>,
) -> Result<Vec<Recorded>, IngressUowError> {
    let mut rows = match cursor {
        Some((key,kind,hash)) => read(db, "SELECT message_key,kind,semantic_identity_hash,payload_version,payload FROM ingress_effect_intents WHERE kind IN (7,21) AND (message_key,kind,semantic_identity_hash) > (?,?,?) ORDER BY message_key,kind,semantic_identity_hash LIMIT ?",crate::db_params![key.to_storage().to_string(),*kind,hash.clone(),PAGE]).await?,
        None => read(db, "SELECT message_key,kind,semantic_identity_hash,payload_version,payload FROM ingress_effect_intents WHERE kind IN (7,21) ORDER BY message_key,kind,semantic_identity_hash LIMIT ?",crate::db_params![PAGE]).await?,
    };
    let mut recorded = Vec::new();
    while let Some(row) = rows.next().await? {
        let key: String = row.get(0)?;
        let kind =
            i32::try_from(row.get::<i64>(1)?).map_err(|_| IngressUowError::EffectIntentConflict)?;
        let hash: Vec<u8> = row.get(2)?;
        if row.get::<i64>(3)? != 1 {
            return Err(IngressUowError::EffectIntentConflict);
        }
        let payload: Vec<u8> = row.get(4)?;
        let intent = IngressEffectIntent::decode_v1(kind, &payload)?;
        if hash != Sha256::digest(intent.semantic_key().storage_identity().as_bytes()).as_slice() {
            return Err(IngressUowError::EffectIntentConflict);
        }
        recorded.push(Recorded {
            message: MessageKey::from_storage(
                key.parse()
                    .map_err(|_| IngressUowError::EffectIntentConflict)?,
            ),
            kind,
            hash,
            intent,
        });
    }
    Ok(recorded)
}
