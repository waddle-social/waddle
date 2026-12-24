use std::collections::{BTreeSet, HashMap, HashSet};

use jid::BareJid;
use thiserror::Error;
use waddle_client_session::judgments::SafetyCategory;
use waddle_client_session::{
    Delivery, HistoryPage, IncomingMessage, ItemKey, LocalEcho, ReplyTo, Timeline, TimelineItem,
};

use crate::adapter::{adapt, content_hashes, display_name, file_hashes, Metadata};
use crate::dto::{
    Attachment, Category, DeliveryUpdate, Encryption, IdentityKind, Item, Reaction, ReplyPreview,
    Score, Scores, TimelineCommand, TimelineSnapshot,
};

const MAX_PENDING_UNSTAMPED: usize = 256;

/// A rejected application-store operation, distinct from an XMPP stanza error.
#[derive(Debug, Error)]
pub enum TimelineError {
    #[error("Timeline belongs to another account; reset it before changing accounts")]
    AccountMismatch,
    #[error("Conversation kind changed without resetting the timeline")]
    ConversationKindMismatch,
    #[error("Conversation has no timeline")]
    MissingConversation,
    #[error("An origin identifier must not be empty")]
    EmptyOriginId,
}

#[derive(Debug)]
struct Conversation {
    timeline: Timeline,
    metadata: Vec<Metadata>,
    group: bool,
    own_nick: Option<String>,
    local_echo_origins: HashSet<String>,
    reflected_origins: HashSet<String>,
    rejection_reasons: HashMap<String, String>,
    pending_unstamped: Vec<IncomingMessage>,
}

impl Conversation {
    fn is_local_echo(&self, item: &TimelineItem) -> bool {
        matches!(
            &item.key,
            ItemKey::Origin(id)
                if self.local_echo_origins.contains(id) && !self.reflected_origins.contains(id)
        )
    }

    fn is_unreflected_local_echo_origin(&self, id: &str) -> bool {
        self.local_echo_origins.contains(id) && !self.reflected_origins.contains(id)
    }

    fn has_stanza(&self, stanza_id: &str) -> bool {
        self.timeline
            .items()
            .iter()
            .any(|item| matches!(&item.key, ItemKey::Stanza(existing) if existing == stanza_id))
    }

    fn target_author_id(&self, target_id: &str) -> Option<Option<&str>> {
        self.timeline
            .items()
            .iter()
            .find(|item| {
                item.key.as_str() == target_id
                    || item.reference_id.as_deref() == Some(target_id)
                    || item.correction_id.as_deref() == Some(target_id)
            })
            .map(|item| item.author_id.as_deref())
    }

    fn flush_pending_unstamped(&mut self) {
        if self.pending_unstamped.is_empty() {
            return;
        }
        let queued = std::mem::take(&mut self.pending_unstamped);
        let mut remaining = Vec::new();
        for mutation in queued {
            let Some(target_id) = mutation
                .replaces_id
                .as_deref()
                .or(mutation.retracts_id.as_deref())
            else {
                continue;
            };
            match self.target_author_id(target_id) {
                Some(Some(_)) => {
                    // Known stable author: reject unstamped mutation.
                }
                Some(None) => {
                    let _ = self.timeline.apply_live(mutation);
                }
                None => remaining.push(mutation),
            }
        }
        self.pending_unstamped = remaining;
    }
}

/// One account's timelines, owned by a native transport or browser adapter.
#[derive(Debug, Default)]
pub struct TimelineStore {
    account: Option<BareJid>,
    conversations: HashMap<BareJid, Conversation>,
}

impl TimelineStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// Apply an operation without touching a network, runtime, clock, or device.
    ///
    /// # Errors
    /// Rejects cross-account use, a changed conversation kind, missing timelines,
    /// and local sends without an origin identifier.
    pub fn execute(&mut self, command: TimelineCommand) -> Result<TimelineSnapshot, TimelineError> {
        match command {
            TimelineCommand::TimelineReset {} => {
                *self = Self::default();
                Ok(TimelineSnapshot::default())
            }
            TimelineCommand::TimelineSnapshot { conversation_jid } => Ok(self
                .conversations
                .get(&conversation_jid)
                .map_or_else(TimelineSnapshot::default, snapshot)),
            TimelineCommand::TimelineIngest(input) => {
                self.bind_account(&input.account_jid)?;
                let conversation = self.conversation(
                    &input.conversation_jid,
                    input.group,
                    input.own_nick.clone(),
                )?;
                let mut messages = Vec::new();
                for message in &input.messages {
                    let Some(mut adapted) = adapt(message, &input) else {
                        continue;
                    };
                    let is_fastening = adapted.incoming.safety_scores.is_some()
                        || adapted.incoming.reaction.is_some()
                        || adapted.incoming.moderates_id.is_some()
                        || adapted.incoming.retracts_id.is_some()
                        || adapted.incoming.replaces_id.is_some();
                    if input.archived && !is_fastening && adapted.incoming.stanza_id.is_some() {
                        if adapted
                            .incoming
                            .origin_id
                            .as_deref()
                            .is_some_and(|id| conversation.is_unreflected_local_echo_origin(id))
                        {
                            adapted.incoming.origin_id = None;
                        }
                        if adapted
                            .incoming
                            .message_id
                            .as_deref()
                            .is_some_and(|id| conversation.is_unreflected_local_echo_origin(id))
                        {
                            adapted.incoming.message_id = None;
                        }
                    } else if !input.archived
                        && !is_fastening
                        && adapted.incoming.own
                        && adapted
                            .incoming
                            .origin_id
                            .as_deref()
                            .is_some_and(|id| conversation.is_unreflected_local_echo_origin(id))
                        && adapted
                            .incoming
                            .stanza_id
                            .as_deref()
                            .is_some_and(|id| conversation.has_stanza(id))
                    {
                        if let Some(origin_id) = adapted.incoming.origin_id.as_deref() {
                            let _ = conversation
                                .timeline
                                .set_delivery(origin_id, Delivery::Sent);
                        }
                        continue;
                    }
                    if !input.archived {
                        if let Some(target_id) = adapted
                            .incoming
                            .replaces_id
                            .as_deref()
                            .or(adapted.incoming.retracts_id.as_deref())
                        {
                            if adapted.incoming.author_id.is_none() {
                                match conversation.target_author_id(target_id) {
                                    Some(Some(_)) => continue,
                                    Some(None) => {}
                                    None => {
                                        if conversation.pending_unstamped.len()
                                            < MAX_PENDING_UNSTAMPED
                                        {
                                            conversation.pending_unstamped.push(adapted.incoming);
                                        }
                                        continue;
                                    }
                                }
                            }
                        }
                    }
                    conversation.metadata.push(adapted.metadata);
                    messages.push(adapted.incoming);
                }
                if input.archived {
                    messages.sort_by_key(|message| message.timestamp_ms);
                    let _ = conversation.timeline.apply_history_page(
                        messages,
                        input.cursor,
                        if input.complete {
                            HistoryPage::Complete
                        } else {
                            HistoryPage::Partial
                        },
                    );
                    conversation.flush_pending_unstamped();
                } else {
                    for message in messages {
                        if message.own {
                            if let Some(origin_id) = message.origin_id.as_ref() {
                                if conversation.local_echo_origins.contains(origin_id) {
                                    conversation.reflected_origins.insert(origin_id.clone());
                                }
                            }
                        }
                        let _ = conversation.timeline.apply_live(message);
                    }
                    conversation.flush_pending_unstamped();
                }
                Ok(snapshot(conversation))
            }
            TimelineCommand::TimelineLocalEcho(input) => {
                if input.origin_id.is_empty() {
                    return Err(TimelineError::EmptyOriginId);
                }
                self.bind_account(&input.account_jid)?;
                let sender = input
                    .own_nick
                    .clone()
                    .unwrap_or_else(|| display_name(&input.account_jid));
                let conversation =
                    self.conversation(&input.conversation_jid, input.group, input.own_nick)?;
                conversation
                    .local_echo_origins
                    .insert(input.origin_id.clone());
                let attachment_hashes = input
                    .attachments
                    .iter()
                    .map(|file| content_hashes(&file.hashes))
                    .collect();
                conversation.metadata.push(Metadata {
                    local_echo: true,
                    ids: vec![input.origin_id.clone()],
                    sender: sender.clone(),
                    author_id: None,
                    origin_id: Some(input.origin_id.clone()),
                    message_id: Some(input.origin_id.clone()),
                    archive_id: None,
                    archive_by: None,
                    marker_requested: false,
                    thread: input.thread,
                    parent_thread_id: input.parent_thread_id,
                    attachment_hashes,
                    sender_display_name: None,
                    subject: None,
                    pin_event: None,
                });
                let _ = conversation.timeline.add_local_echo(LocalEcho {
                    reference_id: (!input.group).then(|| input.origin_id.clone()),
                    origin_id: input.origin_id,
                    sender,
                    body: input.body,
                    timestamp_ms: input.timestamp_ms,
                    reply_to: input.reply_to.map(|reply| ReplyTo {
                        id: reply.id,
                        sender: reply.sender,
                    }),
                    attachments: input
                        .attachments
                        .into_iter()
                        .map(|file| waddle_client_session::Attachment {
                            url: file.url,
                            name: file.name,
                            media_type: file.media_type,
                            size: file.size,
                            inline: file.inline,
                            encryption: file.encryption.map(|value| {
                                waddle_client_session::Encryption {
                                    cipher: value.cipher,
                                    key_b64: value.key_b64,
                                    iv_b64: value.iv_b64,
                                    sha256_b64: value.sha256_b64,
                                    sources: value.sources,
                                }
                            }),
                        })
                        .collect(),
                });
                Ok(snapshot(conversation))
            }
            TimelineCommand::TimelineDelivery {
                conversation_jid,
                origin_id,
                delivery,
                reason,
            } => {
                let conversation = self
                    .conversations
                    .get_mut(&conversation_jid)
                    .ok_or(TimelineError::MissingConversation)?;
                if matches!(delivery, DeliveryUpdate::Rejected) {
                    let diffs = conversation.timeline.reject_send(&origin_id);
                    let failed = !diffs.is_empty()
                        || conversation.timeline.items().iter().any(|item| {
                            item.delivery == Delivery::Failed
                                && (item.key.as_str() == origin_id
                                    || item.correction_id.as_deref() == Some(&origin_id))
                        });
                    if failed {
                        if let Some(reason) = reason.filter(|text| !text.trim().is_empty()) {
                            conversation.rejection_reasons.insert(origin_id, reason);
                        }
                    }
                } else {
                    let _ = conversation.timeline.set_delivery(
                        &origin_id,
                        match delivery {
                            DeliveryUpdate::Sending => Delivery::Sending,
                            DeliveryUpdate::Sent => Delivery::Sent,
                            DeliveryUpdate::Failed | DeliveryUpdate::Rejected => Delivery::Failed,
                        },
                    );
                }
                Ok(snapshot(conversation))
            }
            TimelineCommand::TimelineOwnReactions {
                conversation_jid,
                target_id,
                emojis,
                own_jid,
                timestamp_ms,
            } => {
                self.bind_account(&own_jid)?;
                let conversation = self
                    .conversations
                    .get_mut(&conversation_jid)
                    .ok_or(TimelineError::MissingConversation)?;
                let sender = conversation
                    .own_nick
                    .clone()
                    .unwrap_or_else(|| display_name(&own_jid));
                let _ = conversation.timeline.apply_own_reaction(
                    &target_id,
                    &sender,
                    &emojis,
                    timestamp_ms,
                );
                Ok(snapshot(conversation))
            }
        }
    }

    fn bind_account(&mut self, account: &BareJid) -> Result<(), TimelineError> {
        match &self.account {
            Some(current) if current != account => Err(TimelineError::AccountMismatch),
            Some(_) => Ok(()),
            None => {
                self.account = Some(account.clone());
                Ok(())
            }
        }
    }

    fn conversation(
        &mut self,
        jid: &BareJid,
        group: bool,
        own_nick: Option<String>,
    ) -> Result<&mut Conversation, TimelineError> {
        let conversation = self
            .conversations
            .entry(jid.clone())
            .or_insert_with(|| Conversation {
                timeline: Timeline::new(),
                metadata: Vec::new(),
                group,
                own_nick: own_nick.clone(),
                local_echo_origins: HashSet::new(),
                reflected_origins: HashSet::new(),
                rejection_reasons: HashMap::new(),
                pending_unstamped: Vec::new(),
            });
        if conversation.group != group {
            return Err(TimelineError::ConversationKindMismatch);
        }
        if own_nick.is_some() {
            conversation.own_nick = own_nick;
        }
        Ok(conversation)
    }
}

#[derive(Hash, PartialEq, Eq)]
enum MetadataKey<'a> {
    Stanza(&'a str),
    Origin(&'a str),
}

fn snapshot(conversation: &Conversation) -> TimelineSnapshot {
    let mut metadata_by_id: HashMap<MetadataKey<'_>, Vec<&Metadata>> = HashMap::new();
    for meta in &conversation.metadata {
        if let Some(id) = meta.archive_id.as_deref() {
            metadata_by_id
                .entry(MetadataKey::Stanza(id))
                .or_default()
                .push(meta);
        }
        if let Some(id) = meta.origin_id.as_deref() {
            metadata_by_id
                .entry(MetadataKey::Origin(id))
                .or_default()
                .push(meta);
        }
        if let Some(id) = meta
            .message_id
            .as_deref()
            .filter(|id| Some(*id) != meta.origin_id.as_deref())
        {
            metadata_by_id
                .entry(MetadataKey::Origin(id))
                .or_default()
                .push(meta);
        }
    }
    let mut items: Vec<Item> = conversation
        .timeline
        .items()
        .iter()
        .map(|item| {
            let key = match &item.key {
                ItemKey::Stanza(id) => MetadataKey::Stanza(id),
                ItemKey::Origin(id) => MetadataKey::Origin(id),
            };
            project(
                conversation,
                item,
                metadata_by_id.get(&key).map_or(&[], Vec::as_slice),
            )
        })
        .collect();
    items.sort_by_key(|item| item.timestamp_ms);
    TimelineSnapshot {
        items,
        history_complete: conversation.timeline.history_complete(),
        older_cursor: conversation.timeline.older_cursor().map(str::to_string),
    }
}

#[cfg(test)]
impl TimelineStore {
    pub(crate) fn snapshot_by_scan(&self, jid: &BareJid) -> Option<TimelineSnapshot> {
        let conversation = self.conversations.get(jid)?;
        let metadata: Vec<&Metadata> = conversation.metadata.iter().collect();
        let mut items: Vec<Item> = conversation
            .timeline
            .items()
            .iter()
            .map(|item| project(conversation, item, &metadata))
            .collect();
        items.sort_by_key(|item| item.timestamp_ms);
        Some(TimelineSnapshot {
            items,
            history_complete: conversation.timeline.history_complete(),
            older_cursor: conversation.timeline.older_cursor().map(str::to_string),
        })
    }
}

fn metadata_belongs_to(local_echo: bool, item: &TimelineItem, meta: &Metadata) -> bool {
    if local_echo && matches!(&item.key, ItemKey::Origin(_)) && !meta.local_echo {
        return false;
    }
    (match &item.key {
        ItemKey::Stanza(id) => meta.archive_id.as_ref() == Some(id),
        ItemKey::Origin(id) => {
            meta.origin_id.as_ref() == Some(id) || meta.message_id.as_ref() == Some(id)
        }
    }) && match (&item.author_id, &meta.author_id) {
        (Some(author), Some(candidate)) => author == candidate,
        (Some(_), None) => false,
        (None, _) => item.sender == meta.sender,
    }
}

fn project(conversation: &Conversation, item: &TimelineItem, metadata: &[&Metadata]) -> Item {
    let local_echo = conversation.is_local_echo(item);
    let mut matching: Vec<&Metadata> = metadata
        .iter()
        .copied()
        .filter(|meta| metadata_belongs_to(local_echo, item, meta))
        .collect();
    let mut trusted = None;
    let mut ambiguous = false;
    for meta in &matching {
        if let Some(id) = meta.archive_id.as_deref() {
            let identity = (id, meta.archive_by.as_ref());
            if trusted.is_some_and(|previous| previous != identity) {
                ambiguous = true;
                break;
            }
            trusted = Some(identity);
        }
    }
    if ambiguous {
        matching.retain(|meta| meta.archive_id.is_none());
    }
    let meta = matching.last();
    let rejection_reason = (item.delivery == Delivery::Failed)
        .then(|| {
            meta.and_then(|meta| meta.origin_id.as_deref())
                .or(match &item.key {
                    ItemKey::Origin(id) => Some(id.as_str()),
                    ItemKey::Stanza(_) => item.correction_id.as_deref(),
                })
                .and_then(|id| conversation.rejection_reasons.get(id).cloned())
        })
        .flatten();
    Item {
        id: item.key.as_str().to_string(),
        identity_kind: match &item.key {
            ItemKey::Origin(_) => IdentityKind::Origin,
            ItemKey::Stanza(_) => IdentityKind::Stanza,
        },
        local_echo,
        identity_ids: matching
            .iter()
            .flat_map(|meta| meta.ids.iter().cloned())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect(),
        sender: item.sender.clone(),
        author_id: item.author_id.clone(),
        own: item.own,
        body: item.body.clone(),
        timestamp_ms: item.timestamp_ms,
        delivery: match item.delivery {
            Delivery::Sending => "sending",
            Delivery::Sent => "sent",
            Delivery::Failed => "failed",
            _ => "received",
        },
        rejection_reason,
        edited: item.edited,
        retracted: item.retracted,
        reference_id: item.reference_id.clone(),
        correction_id: item.correction_id.clone().or_else(|| {
            meta.and_then(|meta| meta.origin_id.clone().or_else(|| meta.message_id.clone()))
        }),
        reply: item.reply.as_ref().map(|reply| ReplyPreview {
            target_id: reply.target_id.clone(),
            sender: reply.sender.clone(),
            snippet: reply.snippet.clone(),
            target_retracted: reply.target_retracted,
        }),
        reactions: item
            .reactions
            .iter()
            .map(|reaction| Reaction {
                emoji: reaction.emoji.clone(),
                count: reaction.count,
                own: reaction.own,
            })
            .collect(),
        attachments: item
            .attachments
            .iter()
            .enumerate()
            .map(|(index, file)| Attachment {
                url: file.url.clone(),
                name: file.name.clone(),
                media_type: file.media_type.clone(),
                size: file.size,
                inline: file.inline,
                hashes: meta
                    .and_then(|meta| meta.attachment_hashes.get(index))
                    .map(|hashes| file_hashes(hashes))
                    .unwrap_or_default(),
                encryption: file.encryption.as_ref().map(|value| Encryption {
                    cipher: value.cipher.clone(),
                    key_b64: value.key_b64.clone(),
                    iv_b64: value.iv_b64.clone(),
                    sha256_b64: value.sha256_b64.clone(),
                    sources: value.sources.clone(),
                }),
            })
            .collect(),
        score_badges: item.scores.as_ref().map_or_else(Vec::new, |scores| {
            let mut badges = Vec::new();
            if let Some(leading) = scores.leading() {
                badges.push(leading.category.label());
            }
            if scores
                .notable()
                .iter()
                .any(|score| score.category == SafetyCategory::IsQuestion)
            {
                badges.push(SafetyCategory::IsQuestion.label());
            }
            badges
        }),
        scores: item.scores.as_ref().map(|scores| Scores {
            model_version: scores.model_version.clone(),
            scores: scores
                .scores
                .iter()
                .filter_map(|score| {
                    let category = match score.category {
                        SafetyCategory::IsQuestion => Category::IsQuestion,
                        SafetyCategory::HateSpeech => Category::HateSpeech,
                        SafetyCategory::Explicit => Category::Explicit,
                        SafetyCategory::Harassment => Category::Harassment,
                        SafetyCategory::Violence => Category::Violence,
                        SafetyCategory::SelfHarm => Category::SelfHarm,
                        SafetyCategory::Spam => Category::Spam,
                        SafetyCategory::Scam => Category::Scam,
                        _ => return None,
                    };
                    Some(Score {
                        category,
                        probability: score.probability.value(),
                        taxonomy_version: score.taxonomy_version.clone(),
                    })
                })
                .collect(),
        }),
        origin_id: meta.and_then(|meta| meta.origin_id.clone()),
        message_id: meta.and_then(|meta| meta.message_id.clone()),
        archive_id: meta.and_then(|meta| meta.archive_id.clone()),
        archive_by: meta.and_then(|meta| meta.archive_by.clone()),
        marker_requested: meta.is_some_and(|meta| meta.marker_requested),
        thread: meta.and_then(|meta| meta.thread.clone()),
        parent_thread_id: meta.and_then(|meta| meta.parent_thread_id.clone()),
        sender_display_name: meta.and_then(|meta| meta.sender_display_name.clone()),
        subject: meta.and_then(|meta| meta.subject.clone()),
        pin_event: meta.and_then(|meta| meta.pin_event.clone()),
    }
}
