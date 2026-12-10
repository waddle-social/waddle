//! Inbox projection of a message that revises an earlier one: an XEP-0308
//! correction, an XEP-0424 retraction or an XEP-0425 moderation.
//!
//! A revision is not a conversation message (XEP-0430 §"Unread Messages"
//! counts messages): it never bumps unread and never becomes a row's last
//! message. It only replaces the preview of a row whose last message is the
//! revised one, with the corrected text or, for a retraction or moderation,
//! nothing. The write is the ordinary inbox upsert of the stored row with the
//! new preview, so planning, recording and replay treat it like any
//! projection; a newer message that lands first keeps its own preview
//! because the upsert only replaces content at least as recent as the row.

use super::groupchat_archive::push_projected_inbox;
use super::{warn, BareJid, Deps, IngressEffectIntent, Jid, Message};
use waddle_xmpp::inbox::runtime::{preview_text, InboxRevision};
use waddle_xmpp::inbox::InboxEntry;
use waddle_xmpp::ingress::InboxProjectionMutation;
use waddle_xmpp::mam::{ArchivedMessage, MamArchiveKind};
use waddle_xmpp_core::mam::ThreadId;
use waddle_xmpp_core::xep0359::{OriginId, StanzaId};

/// The preview a revised row shows: the corrected text, or nothing once the
/// message is retracted or moderated.
fn revised_preview(message: &Message, revision: &InboxRevision) -> Option<String> {
    match revision {
        InboxRevision::Correction(_) => preview_text(message),
        InboxRevision::Retraction(_) | InboxRevision::Moderation(_) => None,
    }
}

/// The room message most recently revised: `(room, room-assigned stanza-id)`
/// and the `last_stanza_id` values a row holds while that message is its
/// last. A revision is projected to every owner of the room one after the
/// other, so this answers all but the first without an archive read. The ids
/// of an archived message never change, so the entry cannot go stale.
///
/// ponytail: one slot for the process; revisions interleaved across rooms
/// evict each other and fall back to the archive read. Make it a small LRU
/// if that shows up.
static REVISED_ROOM_MESSAGE: std::sync::Mutex<Option<RevisedRoomMessage>> =
    std::sync::Mutex::new(None);

struct RevisedRoomMessage {
    room: BareJid,
    target_id: String,
    row_ids: Vec<String>,
}

fn remembered_row_ids(room: &BareJid, target_id: &str) -> Option<Vec<String>> {
    let slot = REVISED_ROOM_MESSAGE.lock().ok()?;
    let revised = slot.as_ref()?;
    (revised.room == *room && revised.target_id == target_id).then(|| revised.row_ids.clone())
}

/// Record the row ids of a revised room message the caller already holds.
pub(super) fn remember_revised_room_message(
    room: &BareJid,
    target_id: &str,
    archived: &ArchivedMessage,
) -> Vec<String> {
    let row_ids = archived_row_ids(archived);
    if let Ok(mut slot) = REVISED_ROOM_MESSAGE.lock() {
        *slot = Some(RevisedRoomMessage {
            room: room.clone(),
            target_id: target_id.to_owned(),
            row_ids: row_ids.clone(),
        });
    }
    row_ids
}

/// Replace the preview of `owner`'s rows for `room` whose last message is the
/// one `message` revises, and push the changed rows to the owner's devices
/// when `push` is set (not for the reviser's own copy, like its own
/// messages).
pub(super) async fn project_groupchat_revision(
    deps: &Deps<'_>,
    owner: &BareJid,
    room: &BareJid,
    message: &Message,
    revision: &InboxRevision,
    push: bool,
) {
    let Some(archive_stanza_id) = waddle_xmpp_core::xep0359::extract_stanza_ids(message)
        .into_iter()
        .find(|id| id.by == *room)
    else {
        warn!(room = %room, "inbox revision: missing room-assigned stanza-id");
        return;
    };
    let Some(inbox) = deps.inbox_of(owner) else {
        return;
    };
    let rows = async {
        let mut rows: Vec<InboxEntry> = inbox.get(owner, room, None).await?.into_iter().collect();
        rows.extend(inbox.list_threads(owner, room).await?);
        Ok::<_, waddle_xmpp::inbox::storage::InboxStorageError>(rows)
    }
    .await;
    let rows = match rows {
        Ok(rows) => rows,
        Err(error) => {
            warn!(%owner, %room, %error, "inbox revision: row read failed; preview not revised");
            return;
        }
    };
    let preview = revised_preview(message, revision);
    // An owner whose rows already show this preview costs no archive read.
    if rows.iter().all(|entry| entry.preview == preview) {
        return;
    }
    let Some(last_ids) = groupchat_row_ids(deps, room, revision).await else {
        return;
    };
    for mut entry in rows {
        if !last_ids.contains(&entry.last_stanza_id) || entry.preview == preview {
            continue;
        }
        entry.preview.clone_from(&preview);
        let mutation = match entry.thread_id.as_deref().map(ThreadId::try_new) {
            None => InboxProjectionMutation::GroupchatChannel {
                room: room.clone(),
                increment_unread: false,
            },
            Some(Some(thread_id)) => InboxProjectionMutation::GroupchatThread {
                room: room.clone(),
                thread_id,
            },
            Some(None) => continue,
        };
        let outcome = deps
            .effects
            .execute(
                super::effects::room::planned_durable(
                    super::effects::room::DurableRoomEffect::ProjectGroupchatInbox {
                        owner: owner.clone(),
                        entry: Box::new(entry),
                        archive_stanza_id: archive_stanza_id.clone(),
                        is_recipient: false,
                        recovery: None,
                    },
                ),
                deps,
            )
            .await;
        match outcome {
            super::effects::EffectOutcome::Inbox(Err(error)) => {
                warn!(%owner, %room, %error, "inbox revision: preview upsert failed");
            }
            outcome @ (super::effects::EffectOutcome::Inbox(Ok(_))
            | super::effects::EffectOutcome::PlannedInbox(_)) => {
                deps.capture_intent(IngressEffectIntent::InboxProject {
                    owner: owner.clone(),
                    mutation,
                });
                if push {
                    push_projected_inbox(deps, owner, outcome).await;
                }
            }
            _ => {}
        }
    }
}

/// The `last_stanza_id` values a room row holds while the revised message is
/// its last message: the message id the room row is keyed by, plus the
/// origin-id and archive id of the same message.
async fn groupchat_row_ids(
    deps: &Deps<'_>,
    room: &BareJid,
    revision: &InboxRevision,
) -> Option<Vec<String>> {
    let target_id = match revision {
        // XEP-0308 §3: `<replace id/>` names the original message id, which
        // is what a room row stores.
        InboxRevision::Correction(correction) => return Some(vec![correction.replaces_id.clone()]),
        // XEP-0424 §"Group Chats" / XEP-0425: the room-assigned stanza-id.
        InboxRevision::Retraction(retraction) => retraction.retracts_id.as_str(),
        InboxRevision::Moderation(moderation) => moderation.target_id.as_str(),
    };
    if let Some(ids) = remembered_row_ids(room, target_id) {
        return Some(ids);
    }
    match deps.mam_of(room)?.get_message(target_id).await {
        Ok(archived) => archived
            .filter(|row| row.to.to_bare() == *room)
            .map(|row| remember_revised_room_message(room, target_id, &row)),
        Err(error) => {
            warn!(%room, %error, "inbox revision: revised message lookup failed");
            None
        }
    }
}

fn archived_row_ids(archived: &ArchivedMessage) -> Vec<String> {
    let mut ids = vec![archived.id.clone()];
    ids.extend(archived.stanza_id.as_ref().map(|id| id.id.clone()));
    ids.extend(archived.origin_id.as_ref().map(|id| id.as_str().to_owned()));
    ids
}

/// Replace the preview of `owner`'s direct row with `peer` when its last
/// message is the one `message` revises. `archive_ref` is the revision's own
/// archive id in the owner's archive.
pub(super) async fn project_direct_revision(
    deps: &Deps<'_>,
    owner: &BareJid,
    peer: &BareJid,
    message: &Message,
    archive_ref: &StanzaId,
    revision: &InboxRevision,
) {
    let (Some(inbox), Some(mam)) = (deps.inbox_of(owner), deps.mam_of(owner)) else {
        return;
    };
    let target_id = match revision {
        InboxRevision::Correction(correction) => correction.replaces_id.as_str(),
        InboxRevision::Retraction(retraction) => retraction.retracts_id.as_str(),
        InboxRevision::Moderation(moderation) => moderation.target_id.as_str(),
    };
    // A direct row is keyed by the owner's archive id of its last message.
    // The revision names the author's message id or origin-id, and only the
    // author may revise, so the revised message is one this sender authored.
    let Some(author) = message.from.as_ref().map(Jid::to_bare) else {
        return;
    };
    let is_recipient = author != *owner;
    let archived = match mam
        .get_message_by_sender_and_origin_id(
            owner,
            MamArchiveKind::Personal,
            &Jid::from(author),
            &OriginId::new(target_id),
        )
        .await
    {
        Ok(Some(archived)) => archived,
        Ok(None) => return,
        Err(error) => {
            warn!(%owner, %peer, %error, "inbox revision: revised message lookup failed");
            return;
        }
    };
    let mut entry = match inbox.get(owner, peer, None).await {
        Ok(Some(entry)) => entry,
        Ok(None) => return,
        Err(error) => {
            warn!(%owner, %peer, %error, "inbox revision: row read failed; preview not revised");
            return;
        }
    };
    let preview = revised_preview(message, revision);
    if entry.last_stanza_id != archived.id || entry.preview == preview {
        return;
    }
    entry.preview = preview;
    // The row keeps naming the revised message, so the write waits on the
    // revision's own archive entry instead of the row's.
    let planned = super::effects::PlannedEffect::new(super::effects::Effect::Durable(
        super::effects::DurableEffect::Direct(
            super::effects::direct::DurableDirectEffect::ProjectInbox {
                owner: owner.clone(),
                entry: Box::new(entry.clone()),
                increment_unread: false,
            },
        ),
    ))
    .with_dependency(super::effects::PlanEffectDependency::AfterArchive {
        archive: owner.clone(),
        minted: archive_ref.clone(),
    });
    match deps.effects.execute(planned, deps).await {
        super::effects::EffectOutcome::Inbox(Err(error)) => {
            warn!(%owner, %peer, %error, "inbox revision: preview upsert failed");
        }
        outcome @ (super::effects::EffectOutcome::Inbox(Ok(_))
        | super::effects::EffectOutcome::PlannedInbox(_)) => {
            deps.capture_intent(IngressEffectIntent::InboxProject {
                owner: owner.clone(),
                mutation: InboxProjectionMutation::Direct {
                    entry,
                    increment_unread: false,
                },
            });
            if is_recipient {
                push_projected_inbox(deps, owner, outcome).await;
            }
        }
        _ => {}
    }
}

/// XEP-0424 §Tombstones / XEP-0425: cancel the XEP-0357 notifications still
/// pending for the retracted message, so no push announces it or carries its
/// text.
pub(crate) async fn cancel_pending_notifications(
    state: &super::WebSocketState,
    target: &waddle_xmpp::tombstone::TombstoneTarget,
) {
    use waddle_xmpp::tombstone::TombstoneTarget;
    let (conversation, archive_stanza_id) = match target {
        TombstoneTarget::Groupchat { stanza_id, room } => (
            room.clone(),
            StanzaId::new(stanza_id.clone(), Jid::from(room.clone())),
        ),
        // A direct candidate is keyed by the recipient's own archive id of
        // the message, which the retraction's wire id resolves to there.
        TombstoneTarget::Direct {
            wire_id,
            author,
            archive,
        } => {
            let archived = state
                .mam_storage_of(archive)
                .get_message_by_sender_and_origin_id(
                    archive,
                    MamArchiveKind::Personal,
                    &Jid::from(author.clone()),
                    &OriginId::new(wire_id.clone()),
                )
                .await;
            match archived {
                Ok(Some(archived)) => (
                    author.clone(),
                    StanzaId::new(archived.id, Jid::from(archive.clone())),
                ),
                Ok(None) => return,
                Err(error) => {
                    warn!(%archive, %error, "retraction: pending notification lookup failed");
                    return;
                }
            }
        }
        // A correction never creates a notification of its own.
        TombstoneTarget::GroupchatCorrection { .. } => return,
    };
    if let Err(error) = state
        .deps
        .protocol
        .notification_outbox
        .cancel_retracted_message(&conversation, &archive_stanza_id)
        .await
    {
        warn!(%conversation, %error, "retraction: pending notifications were not cancelled");
    }
}
