//! Messaging protocol adaptation, XEP-0394 markup, XEP-0372/0050/0004 composer
//! helpers, persisted `0o600` outbox, pins, typing (XEP-0085), read markers &
//! MDS sync (XEP-0333/0490), message action rules, and XEP-0492 notification rules.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::Path;
use std::time::{Duration, Instant};

use chrono::DateTime;
use serde::{Deserialize, Serialize};
use waddle_client_session::{strip_fallback, Attachment, Encryption, IncomingMessage, ReplyTo};
use waddle_xmpp_client_ffi::{
    WaddleArchivedMessage, WaddleExtensionCommand, WaddleExtensionCommandFormField,
    WaddleExtensionCommandScope, WaddleExtensionFieldType, WaddleExtensionFormField,
    WaddleMarkupSpan, WaddleMarkupSpanType, WaddleMessage, WaddleMucAffiliation, WaddleNotifyMode,
    WaddlePinEntry, WaddlePinPermission, WaddleSharedFile, WaddleStanzaId,
};

use crate::core::accounts::{outbox_path, AccountKey};
use crate::core::settings::Settings;
use crate::core::storage::write_atomic;

/// XEP-0359: trust `stanza_id` only when its `by` matches the expected archive
/// authority (`room_jid` for MUC, `own_bare_jid` for DM).
pub fn verified_stanza_id(
    stanza_id: Option<&str>,
    stanza_id_by: Option<&str>,
    expected_authority: &str,
) -> Option<String> {
    let id = stanza_id.filter(|s| !s.is_empty())?;
    let by = stanza_id_by?;
    by.eq_ignore_ascii_case(expected_authority)
        .then(|| id.to_owned())
}

/// XEP-0359: check the primary `(stanza_id, stanza_id_by)` pair first, then fall
/// back to scanning every `<stanza-id/>` entry for the trusted authority.
pub fn verified_stanza_id_from_list(
    stanza_id: Option<&str>,
    stanza_id_by: Option<&str>,
    stanza_ids: &[WaddleStanzaId],
    expected_authority: &str,
) -> Option<String> {
    verified_stanza_id(stanza_id, stanza_id_by, expected_authority).or_else(|| {
        stanza_ids
            .iter()
            .find(|entry| !entry.id.is_empty() && entry.by.eq_ignore_ascii_case(expected_authority))
            .map(|entry| entry.id.clone())
    })
}

/// Normalize sender bare JID from a JID string (stripping resource).
pub fn bare_jid_str(raw: &str) -> &str {
    raw.split('/').next().unwrap_or(raw)
}

/// Convert `WaddleSharedFile` entries from FFI to `waddle_client_session::Attachment`.
pub fn adapt_attachments(files: &[WaddleSharedFile]) -> Vec<Attachment> {
    files
        .iter()
        .map(|f| Attachment {
            url: f.url.clone(),
            name: f.name.clone(),
            media_type: f.media_type.clone(),
            size: f.size,
            inline: f.disposition.eq_ignore_ascii_case("inline"),
            encryption: f.encrypted.as_ref().map(|enc| Encryption {
                cipher: enc.cipher.clone(),
                key_b64: enc.key_b64.clone(),
                iv_b64: enc.iv_b64.clone(),
                sha256_b64: enc
                    .hashes
                    .iter()
                    .filter(|h| {
                        matches!(
                            h.algo.to_ascii_lowercase().as_str(),
                            "sha-256" | "sha256" | "sha-2-256"
                        )
                    })
                    .map(|h| h.value_b64.clone())
                    .collect(),
                sources: enc.sources.clone(),
            }),
        })
        .collect()
}

pub fn parse_timestamp_ms(raw: Option<&str>) -> i64 {
    raw.and_then(|ts| DateTime::parse_from_rfc3339(ts).ok())
        .map(|dt| dt.timestamp_millis())
        .unwrap_or_else(|| chrono::Utc::now().timestamp_millis())
}

/// Adapt a live `WaddleMessage` into a `waddle_client_session::IncomingMessage`
/// for a specific conversation, enforcing XEP-0359 authority and bare-room-only
/// moderation / Jev safety-score rules.
pub fn adapt_live_message(
    msg: &WaddleMessage,
    conversation_jid: &str,
    is_muc: bool,
    own_bare_jid: &str,
    own_nick: Option<&str>,
) -> IncomingMessage {
    let authority = if is_muc {
        conversation_jid
    } else {
        own_bare_jid
    };
    let verified_sid = verified_stanza_id_from_list(
        msg.stanza_id.as_deref(),
        msg.stanza_id_by.as_deref(),
        &msg.stanza_ids,
        authority,
    );
    let from_raw = msg.from.as_deref().unwrap_or("");
    let sender_bare = bare_jid_str(from_raw);
    let from_room_exact = is_muc && from_raw.eq_ignore_ascii_case(conversation_jid);

    let own = if is_muc {
        let nick = from_raw.split_once('/').map(|(_, n)| n);
        own_nick.is_some() && nick == own_nick
    } else {
        sender_bare.eq_ignore_ascii_case(own_bare_jid)
            || matches!(
                msg.carbon,
                Some(waddle_xmpp_client_ffi::WaddleCarbonDirection::Sent)
            )
    };

    let sender = if is_muc {
        msg.sender_display_name
            .clone()
            .or_else(|| from_raw.split_once('/').map(|(_, n)| n.to_owned()))
            .unwrap_or_else(|| sender_bare.to_owned())
    } else {
        msg.sender_display_name.clone().unwrap_or_else(|| {
            sender_bare
                .split('@')
                .next()
                .unwrap_or(sender_bare)
                .to_owned()
        })
    };

    let raw_body = msg.body.as_deref();
    let body = raw_body.map(|text| {
        if let (Some(start), Some(end)) = (msg.reply_fallback_start, msg.reply_fallback_end) {
            strip_fallback(text, start, end)
        } else {
            text.to_owned()
        }
    });

    let reference_id = if is_muc {
        verified_sid.clone()
    } else {
        msg.origin_id.clone().or_else(|| msg.id.clone())
    };

    let moderates_id = if from_room_exact {
        msg.moderation_target_id.clone()
    } else {
        None
    };

    let (score_target, safety_scores) = if from_room_exact {
        adapt_safety_scores(msg.safety_scores.as_ref(), conversation_jid)
    } else {
        (None, None)
    };

    IncomingMessage {
        stanza_id: verified_sid,
        origin_id: msg.origin_id.clone(),
        message_id: msg.id.clone(),
        reference_id,
        sender,
        author_id: (!is_muc).then(|| sender_bare.to_owned()),
        own,
        body,
        timestamp_ms: parse_timestamp_ms(msg.timestamp.as_deref()),
        replaces_id: msg.replaces_id.clone(),
        retracts_id: msg.retracts_id.clone(),
        moderates_id,
        tombstone: msg.is_retracted,
        reply_to: msg.reply_to_id.as_ref().map(|id| ReplyTo {
            id: id.clone(),
            sender: msg.reply_to_sender.clone(),
        }),
        reaction: msg.reaction_target_id.as_ref().map(|target_id| {
            waddle_client_session::ReactionUpdate {
                target_id: target_id.clone(),
                emojis: msg.reaction_emojis.clone(),
            }
        }),
        score_target,
        safety_scores,
        attachments: adapt_attachments(&msg.shared_files),
    }
}

/// Adapt an archived MAM message into `IncomingMessage`.
pub fn adapt_archived_message(
    msg: &WaddleArchivedMessage,
    conversation_jid: &str,
    is_muc: bool,
    own_bare_jid: &str,
    own_nick: Option<&str>,
) -> IncomingMessage {
    let authority = if is_muc {
        conversation_jid
    } else {
        own_bare_jid
    };
    let verified_sid = verified_stanza_id_from_list(
        msg.stanza_id.as_deref(),
        msg.stanza_id_by.as_deref(),
        &msg.stanza_ids,
        authority,
    );
    let from_raw = msg.from.as_deref().unwrap_or("");
    let sender_bare = bare_jid_str(from_raw);
    let from_room_exact = is_muc && from_raw.eq_ignore_ascii_case(conversation_jid);

    let own = if is_muc {
        let nick = from_raw.split_once('/').map(|(_, n)| n);
        msg.author_real_jid
            .as_deref()
            .is_some_and(|real| bare_jid_str(real).eq_ignore_ascii_case(own_bare_jid))
            || (own_nick.is_some() && nick == own_nick)
    } else {
        sender_bare.eq_ignore_ascii_case(own_bare_jid)
    };

    let sender = if is_muc {
        msg.sender_display_name
            .clone()
            .or_else(|| from_raw.split_once('/').map(|(_, n)| n.to_owned()))
            .unwrap_or_else(|| sender_bare.to_owned())
    } else {
        msg.sender_display_name.clone().unwrap_or_else(|| {
            sender_bare
                .split('@')
                .next()
                .unwrap_or(sender_bare)
                .to_owned()
        })
    };

    let body = msg.body.as_deref().map(|text| {
        if let (Some(start), Some(end)) = (msg.reply_fallback_start, msg.reply_fallback_end) {
            strip_fallback(text, start, end)
        } else {
            text.to_owned()
        }
    });

    let reference_id = if is_muc {
        verified_sid.clone()
    } else {
        msg.origin_id.clone().or_else(|| msg.id.clone())
    };

    let moderates_id = if from_room_exact {
        msg.moderation_target_id.clone()
    } else {
        None
    };

    let (score_target, safety_scores) = if from_room_exact {
        adapt_safety_scores(msg.safety_scores.as_ref(), conversation_jid)
    } else {
        (None, None)
    };

    IncomingMessage {
        stanza_id: verified_sid,
        origin_id: msg.origin_id.clone(),
        message_id: msg.id.clone(),
        reference_id,
        sender,
        author_id: msg
            .author_real_jid
            .clone()
            .or_else(|| (!is_muc).then(|| sender_bare.to_owned())),
        own,
        body,
        timestamp_ms: parse_timestamp_ms(msg.timestamp.as_deref()),
        replaces_id: msg.replaces_id.clone(),
        retracts_id: msg.retracts_id.clone(),
        moderates_id,
        tombstone: msg.is_retracted,
        reply_to: msg.reply_to_id.as_ref().map(|id| ReplyTo {
            id: id.clone(),
            sender: msg.reply_to_sender.clone(),
        }),
        reaction: msg.reaction_target_id.as_ref().map(|target_id| {
            waddle_client_session::ReactionUpdate {
                target_id: target_id.clone(),
                emojis: msg.reaction_emojis.clone(),
            }
        }),
        score_target,
        safety_scores,
        attachments: adapt_attachments(&msg.shared_files),
    }
}

fn adapt_safety_scores(
    raw: Option<&waddle_xmpp_client_ffi::WaddleSafetyScoresFastening>,
    room_jid: &str,
) -> (
    Option<waddle_client_session::judgments::ScoreTarget>,
    Option<waddle_client_session::judgments::SafetyScoresFastening>,
) {
    let Some(raw) = raw else {
        return (None, None);
    };
    let Ok(stanza_by) = raw.target_stanza_by.parse::<jid::BareJid>() else {
        return (None, None);
    };
    if !stanza_by.to_string().eq_ignore_ascii_case(room_jid) {
        return (None, None);
    }
    let target = waddle_client_session::judgments::ScoreTarget {
        origin_id: raw.target_origin_id.clone(),
        stanza_id: raw.target_stanza_id.clone(),
        stanza_by,
    };
    let scores = raw
        .scores
        .scores
        .iter()
        .filter_map(|s| {
            let prob = waddle_client_session::judgments::Probability::try_new(s.probability)?;
            let cat = match s.category {
                waddle_xmpp_client_ffi::WaddleSafetyCategory::IsQuestion => {
                    waddle_client_session::judgments::SafetyCategory::IsQuestion
                }
                waddle_xmpp_client_ffi::WaddleSafetyCategory::HateSpeech => {
                    waddle_client_session::judgments::SafetyCategory::HateSpeech
                }
                waddle_xmpp_client_ffi::WaddleSafetyCategory::Explicit => {
                    waddle_client_session::judgments::SafetyCategory::Explicit
                }
                waddle_xmpp_client_ffi::WaddleSafetyCategory::Harassment => {
                    waddle_client_session::judgments::SafetyCategory::Harassment
                }
                waddle_xmpp_client_ffi::WaddleSafetyCategory::Violence => {
                    waddle_client_session::judgments::SafetyCategory::Violence
                }
                waddle_xmpp_client_ffi::WaddleSafetyCategory::SelfHarm => {
                    waddle_client_session::judgments::SafetyCategory::SelfHarm
                }
                waddle_xmpp_client_ffi::WaddleSafetyCategory::Spam => {
                    waddle_client_session::judgments::SafetyCategory::Spam
                }
                waddle_xmpp_client_ffi::WaddleSafetyCategory::Scam => {
                    waddle_client_session::judgments::SafetyCategory::Scam
                }
            };
            Some(waddle_client_session::judgments::SafetyScore {
                category: cat,
                probability: prob,
                taxonomy_version: s.taxonomy_version.clone(),
            })
        })
        .collect();
    let safety = waddle_client_session::judgments::SafetyScoresFastening {
        target: target.clone(),
        source_revision_id: raw.source_revision_id.clone(),
        scores: waddle_client_session::judgments::SafetyScores {
            model_version: raw.scores.model_version.clone(),
            scores,
        },
    };
    (Some(target), Some(safety))
}

// ── Persisted Outbox (0600 atomic, text-only invariant) ──────────────────────

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct OutboxEntry {
    pub origin_id: String,
    pub conversation_jid: String,
    pub is_muc: bool,
    pub thread_id: Option<String>,
    pub parent_thread_id: Option<String>,
    pub body: String,
    pub reply_to_id: Option<String>,
    pub reply_to_sender: Option<String>,
    pub created_ms: i64,
}

#[derive(Debug, Default)]
pub struct Outbox {
    entries: Vec<OutboxEntry>,
    /// File/sticker messages are kept in memory only (never persisted to disk so
    /// XEP-0448 keys never touch the filesystem).
    ephemeral_failed: HashSet<String>,
}

impl Outbox {
    pub fn load_for(key: &AccountKey) -> Self {
        let Ok(path) = outbox_path(key) else {
            return Self::default();
        };
        Self::load_from(&path)
    }

    pub fn load_from(path: &Path) -> Self {
        let entries = match fs::read(path) {
            Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_default(),
            Err(_) => Vec::new(),
        };
        Self {
            entries,
            ephemeral_failed: HashSet::new(),
        }
    }

    pub fn save_for(&self, key: &AccountKey) {
        if let Ok(path) = outbox_path(key) {
            let _ = self.save_to(&path);
        }
    }

    pub fn save_to(&self, path: &Path) -> std::io::Result<()> {
        let json = serde_json::to_vec_pretty(&self.entries).map_err(std::io::Error::other)?;
        write_atomic(path, &json, 0o600)
    }

    pub fn enqueue(&mut self, entry: OutboxEntry) {
        if !self
            .entries
            .iter()
            .any(|existing| existing.origin_id == entry.origin_id)
        {
            self.entries.push(entry);
        }
    }

    pub fn acknowledge(&mut self, origin_id: &str) -> bool {
        let before = self.entries.len();
        self.entries.retain(|entry| entry.origin_id != origin_id);
        self.ephemeral_failed.remove(origin_id);
        self.entries.len() != before
    }

    pub fn mark_ephemeral_failed(&mut self, origin_id: String) {
        self.ephemeral_failed.insert(origin_id);
    }

    pub fn is_ephemeral_failed(&self, origin_id: &str) -> bool {
        self.ephemeral_failed.contains(origin_id)
    }

    /// Reconcile against newly fetched archive origin ids so already-delivered
    /// entries are never sent twice on reconnect.
    pub fn reconcile_archived(&mut self, seen_origin_ids: &HashSet<String>) -> bool {
        let before = self.entries.len();
        self.entries
            .retain(|entry| !seen_origin_ids.contains(&entry.origin_id));
        self.entries.len() != before
    }

    pub fn entries(&self) -> &[OutboxEntry] {
        &self.entries
    }
}

// ── XEP-0394 Markup & Per-Account Span Index ─────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FormatKind {
    Bold,
    Italic,
    Strikethrough,
    Code,
    CodeBlock,
    Quote,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MarkupSpan {
    pub kind: MarkupSpanKind,
    pub start: usize,
    pub end: usize,
    pub uri: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MarkupSpanKind {
    Bold,
    Italic,
    Strikethrough,
    Code,
    CodeBlock,
    Blockquote,
    Link,
}

impl From<&WaddleMarkupSpan> for MarkupSpan {
    fn from(span: &WaddleMarkupSpan) -> Self {
        Self {
            kind: match span.span_type {
                WaddleMarkupSpanType::Bold => MarkupSpanKind::Bold,
                WaddleMarkupSpanType::Italic => MarkupSpanKind::Italic,
                WaddleMarkupSpanType::Strikethrough => MarkupSpanKind::Strikethrough,
                WaddleMarkupSpanType::Code => MarkupSpanKind::Code,
                WaddleMarkupSpanType::CodeBlock => MarkupSpanKind::CodeBlock,
                WaddleMarkupSpanType::Blockquote => MarkupSpanKind::Blockquote,
                WaddleMarkupSpanType::Link => MarkupSpanKind::Link,
            },
            start: span.start as usize,
            end: span.end as usize,
            uri: span.uri.clone(),
        }
    }
}

/// Per-account bounded index of XEP-0394 spans keyed by `(conversation_key, ref_id)`.
#[derive(Debug, Default)]
pub struct MarkupIndex {
    entries: HashMap<(String, String), Vec<MarkupSpan>>,
}

impl MarkupIndex {
    const MAX_ENTRIES: usize = 4096;

    pub fn insert(&mut self, conversation_key: &str, message_id: &str, spans: Vec<MarkupSpan>) {
        if spans.is_empty() {
            return;
        }
        if self.entries.len() >= Self::MAX_ENTRIES {
            if let Some(first) = self.entries.keys().next().cloned() {
                self.entries.remove(&first);
            }
        }
        self.entries
            .insert((conversation_key.to_owned(), message_id.to_owned()), spans);
    }

    pub fn get(&self, conversation_key: &str, message_id: &str) -> Option<&[MarkupSpan]> {
        self.entries
            .get(&(conversation_key.to_owned(), message_id.to_owned()))
            .map(Vec::as_slice)
    }
}

/// Apply a formatting action to `text` over selection `[start_char, end_char)`.
pub fn apply_format_edit(
    text: &str,
    start_char: usize,
    end_char: usize,
    kind: FormatKind,
) -> String {
    let chars: Vec<char> = text.chars().collect();
    let start = start_char.min(chars.len());
    let end = end_char.clamp(start, chars.len());
    let before: String = chars[..start].iter().collect();
    let selected: String = chars[start..end].iter().collect();
    let after: String = chars[end..].iter().collect();
    match kind {
        FormatKind::Bold => format!("{before}**{selected}**{after}"),
        FormatKind::Italic => format!("{before}_{selected}_{after}"),
        FormatKind::Strikethrough => format!("{before}~~{selected}~~{after}"),
        FormatKind::Code => format!("{before}`{selected}`{after}"),
        FormatKind::CodeBlock => format!("{before}```\n{selected}\n```{after}"),
        FormatKind::Quote => {
            if selected.is_empty() {
                format!("{before}> {after}")
            } else {
                let quoted = selected
                    .lines()
                    .map(|line| format!("> {line}"))
                    .collect::<Vec<_>>()
                    .join("\n");
                format!("{before}{quoted}{after}")
            }
        }
    }
}

/// Parse lightweight markdown markers (`**bold**`, `_italic_`, `~~strike~~`, `` `code` ``)
/// into plain body text + XEP-0394 spans (`WaddleMarkupSpan`) on send.
pub fn parse_composer_markup(input: &str) -> (String, Vec<WaddleMarkupSpan>) {
    let mut out = String::new();
    let mut spans = Vec::new();
    let chars: Vec<char> = input.chars().collect();
    let mut i = 0;
    let mut out_char_len = 0usize;

    while i < chars.len() {
        if i + 1 < chars.len() && chars[i] == '*' && chars[i + 1] == '*' {
            if let Some(end) = find_double(&chars, i + 2, '*') {
                let start_pos = out_char_len;
                for &c in &chars[i + 2..end] {
                    out.push(c);
                    out_char_len += 1;
                }
                if out_char_len > start_pos {
                    spans.push(WaddleMarkupSpan {
                        span_type: WaddleMarkupSpanType::Bold,
                        start: start_pos as u32,
                        end: out_char_len as u32,
                        uri: None,
                    });
                }
                i = end + 2;
                continue;
            }
        }
        if i + 1 < chars.len() && chars[i] == '~' && chars[i + 1] == '~' {
            if let Some(end) = find_double(&chars, i + 2, '~') {
                let start_pos = out_char_len;
                for &c in &chars[i + 2..end] {
                    out.push(c);
                    out_char_len += 1;
                }
                if out_char_len > start_pos {
                    spans.push(WaddleMarkupSpan {
                        span_type: WaddleMarkupSpanType::Strikethrough,
                        start: start_pos as u32,
                        end: out_char_len as u32,
                        uri: None,
                    });
                }
                i = end + 2;
                continue;
            }
        }
        if chars[i] == '`' {
            if let Some(end) = chars[i + 1..]
                .iter()
                .position(|&c| c == '`')
                .map(|p| i + 1 + p)
            {
                let start_pos = out_char_len;
                for &c in &chars[i + 1..end] {
                    out.push(c);
                    out_char_len += 1;
                }
                if out_char_len > start_pos {
                    spans.push(WaddleMarkupSpan {
                        span_type: WaddleMarkupSpanType::Code,
                        start: start_pos as u32,
                        end: out_char_len as u32,
                        uri: None,
                    });
                }
                i = end + 1;
                continue;
            }
        }
        if chars[i] == '_' {
            if let Some(end) = chars[i + 1..]
                .iter()
                .position(|&c| c == '_')
                .map(|p| i + 1 + p)
            {
                let start_pos = out_char_len;
                for &c in &chars[i + 1..end] {
                    out.push(c);
                    out_char_len += 1;
                }
                if out_char_len > start_pos {
                    spans.push(WaddleMarkupSpan {
                        span_type: WaddleMarkupSpanType::Italic,
                        start: start_pos as u32,
                        end: out_char_len as u32,
                        uri: None,
                    });
                }
                i = end + 1;
                continue;
            }
        }
        out.push(chars[i]);
        out_char_len += 1;
        i += 1;
    }

    (out, spans)
}

fn find_double(chars: &[char], from: usize, marker: char) -> Option<usize> {
    let mut j = from;
    while j + 1 < chars.len() {
        if chars[j] == marker && chars[j + 1] == marker {
            return Some(j);
        }
        j += 1;
    }
    None
}

/// Reconstruct markdown markers around plain body text + spans for editing.
pub fn spans_to_markers(body: &str, spans: &[MarkupSpan]) -> String {
    let chars: Vec<char> = body.chars().collect();
    let mut sorted = spans.to_vec();
    sorted.sort_by_key(|s| (s.start, std::cmp::Reverse(s.end)));

    let mut out = String::new();
    let mut cursor = 0usize;
    for span in sorted {
        let start = span.start.min(chars.len());
        let end = span.end.clamp(start, chars.len());
        if start < cursor {
            continue;
        }
        for &c in &chars[cursor..start] {
            out.push(c);
        }
        let inner: String = chars[start..end].iter().collect();
        match span.kind {
            MarkupSpanKind::Bold => out.push_str(&format!("**{inner}**")),
            MarkupSpanKind::Italic => out.push_str(&format!("_{inner}_")),
            MarkupSpanKind::Strikethrough => out.push_str(&format!("~~{inner}~~")),
            MarkupSpanKind::Code => out.push_str(&format!("`{inner}`")),
            MarkupSpanKind::CodeBlock => out.push_str(&format!("```\n{inner}\n```")),
            MarkupSpanKind::Blockquote => out.push_str(&format!("> {inner}")),
            MarkupSpanKind::Link => out.push_str(&inner),
        }
        cursor = end;
    }
    for &c in &chars[cursor..] {
        out.push(c);
    }
    out
}

/// Format a message body for display, turning `/me <action>` (XEP-0245) into `* <sender> <action>`.
pub fn format_display_body(sender: &str, body: &str) -> (String, bool) {
    if let Some(rest) = body.strip_prefix("/me ") {
        (format!("* {sender} {rest}"), true)
    } else {
        (body.to_owned(), false)
    }
}

// ── Composer Mentions, Slash Commands, & XEP-0004 Forms ─────────────────────

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MentionCandidate {
    pub label: String,
    pub jid: String,
    pub display_name: Option<String>,
    pub is_broadcast: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SlashAction {
    Me(String),
    Shrug(String),
    Away(Option<String>),
    Active(Option<String>),
    Dnd(Option<String>),
    Extension {
        command: WaddleExtensionCommand,
        inline_arg: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlashSuggestion {
    pub trigger: String,
    pub description: String,
    pub extension: Option<WaddleExtensionCommand>,
}

pub fn builtin_slash_commands() -> Vec<SlashSuggestion> {
    vec![
        SlashSuggestion {
            trigger: "me".into(),
            description: "Send an action message".into(),
            extension: None,
        },
        SlashSuggestion {
            trigger: "shrug".into(),
            description: "Append ¯\\_(ツ)_/¯".into(),
            extension: None,
        },
        SlashSuggestion {
            trigger: "active".into(),
            description: "Set status to Online".into(),
            extension: None,
        },
        SlashSuggestion {
            trigger: "away".into(),
            description: "Set status to Away".into(),
            extension: None,
        },
        SlashSuggestion {
            trigger: "dnd".into(),
            description: "Set status to Do not disturb".into(),
            extension: None,
        },
    ]
}

pub fn slash_suggestions(
    query: &str,
    is_muc: bool,
    extension_commands: &[WaddleExtensionCommand],
) -> Vec<SlashSuggestion> {
    let q = query.trim_start_matches('/').to_ascii_lowercase();
    let mut items = builtin_slash_commands();
    for cmd in extension_commands {
        if cmd.scope == WaddleExtensionCommandScope::Channel && !is_muc {
            continue;
        }
        let trigger = cmd
            .composer_prefix
            .clone()
            .unwrap_or_else(|| cmd.node.clone());
        items.push(SlashSuggestion {
            trigger,
            description: cmd.name.clone(),
            extension: Some(cmd.clone()),
        });
    }
    items
        .into_iter()
        .filter(|item| {
            q.is_empty()
                || item.trigger.to_ascii_lowercase().starts_with(&q)
                || item.description.to_ascii_lowercase().contains(&q)
        })
        .collect()
}

pub fn parse_slash_command(
    text: &str,
    is_muc: bool,
    extension_commands: &[WaddleExtensionCommand],
) -> Option<SlashAction> {
    let trimmed = text.trim();
    let body = trimmed.strip_prefix('/')?;
    let (word, rest) = match body.split_once(char::is_whitespace) {
        Some((w, r)) => (w, r.trim()),
        None => (body, ""),
    };
    let arg = (!rest.is_empty()).then(|| rest.to_owned());
    match word.to_ascii_lowercase().as_str() {
        "me" => arg.map(SlashAction::Me),
        "shrug" => Some(SlashAction::Shrug(match arg {
            Some(prefix) => format!("{prefix} ¯\\_(ツ)_/¯"),
            None => "¯\\_(ツ)_/¯".into(),
        })),
        "away" => Some(SlashAction::Away(arg)),
        "active" => Some(SlashAction::Active(arg)),
        "dnd" => Some(SlashAction::Dnd(arg)),
        _ => {
            let cmd = extension_commands.iter().find(|cmd| {
                (cmd.scope == WaddleExtensionCommandScope::Global || is_muc)
                    && cmd
                        .composer_prefix
                        .as_deref()
                        .is_some_and(|p| p.eq_ignore_ascii_case(word))
            })?;
            Some(SlashAction::Extension {
                command: cmd.clone(),
                inline_arg: arg,
            })
        }
    }
}

/// Filter out blocked/secret XEP-0004 fields before rendering or submitting.
pub fn submit_safe_form_fields(
    fields: &[WaddleExtensionCommandFormField],
    values: &HashMap<String, Vec<String>>,
) -> Vec<WaddleExtensionFormField> {
    fields
        .iter()
        .filter(|field| {
            !field.blocked
                && field.field_type != WaddleExtensionFieldType::TextPrivate
                && field.field_type != WaddleExtensionFieldType::Fixed
        })
        .map(|field| WaddleExtensionFormField {
            var: field.var.clone(),
            values: values
                .get(&field.var)
                .cloned()
                .unwrap_or_else(|| field.values.clone()),
        })
        .collect()
}

// ── Pins, Typing (XEP-0085), Read Sync (XEP-0333/0490), Message Actions, Notify ──

#[derive(Debug, Default)]
pub struct PinsState {
    pub by_room: HashMap<String, Vec<WaddlePinEntry>>,
    pub policy_by_room: HashMap<String, WaddlePinPermission>,
}

impl PinsState {
    /// A room that does not publish a pin policy defaults to admins-only.
    pub fn can_pin(&self, room_jid: &str, affiliation: Option<WaddleMucAffiliation>) -> bool {
        let policy = self
            .policy_by_room
            .get(room_jid)
            .copied()
            .unwrap_or(WaddlePinPermission::AdminsOnly);
        match policy {
            WaddlePinPermission::Anyone => true,
            WaddlePinPermission::AdminsOnly => matches!(
                affiliation,
                Some(WaddleMucAffiliation::Owner | WaddleMucAffiliation::Admin)
            ),
        }
    }

    pub fn is_pinned(&self, room_jid: &str, stanza_id: &str) -> bool {
        self.by_room
            .get(room_jid)
            .is_some_and(|entries| entries.iter().any(|e| e.target_stanza_id == stanza_id))
    }
}

const PEER_TYPING_TTL: Duration = Duration::from_secs(30);
pub const LOCAL_PAUSE_DELAY: Duration = Duration::from_secs(5);

#[derive(Debug, Default)]
pub struct TypingState {
    /// `(conversation_key, sender_label) -> expires_at`.
    peers: HashMap<(String, String), Instant>,
    /// Conversations where we currently hold `composing`.
    local_composing: HashSet<String>,
}

impl TypingState {
    pub fn on_peer_composing(&mut self, conversation_key: &str, sender: &str, now: Instant) {
        self.peers.insert(
            (conversation_key.to_owned(), sender.to_owned()),
            now + PEER_TYPING_TTL,
        );
    }

    pub fn clear_peer(&mut self, conversation_key: &str, sender: &str) {
        self.peers
            .remove(&(conversation_key.to_owned(), sender.to_owned()));
    }

    pub fn active_typers(&mut self, conversation_key: &str, now: Instant) -> Vec<String> {
        self.peers.retain(|_, exp| *exp > now);
        let mut names: Vec<String> = self
            .peers
            .iter()
            .filter(|((conv, _), _)| conv == conversation_key)
            .map(|((_, sender), _)| sender.clone())
            .collect();
        names.sort();
        names
    }

    pub fn set_local_composing(&mut self, conversation_key: &str, composing: bool) -> bool {
        if composing {
            self.local_composing.insert(conversation_key.to_owned())
        } else {
            self.local_composing.remove(conversation_key)
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MessageAction {
    React,
    Reply,
    OpenThread,
    Pin,
    Unpin,
    CopyText,
    Edit,
    Delete,
    ModeratorRemove,
    Retry,
    Discard,
}

#[derive(Debug, Clone, Copy)]
pub struct MessageActionContext {
    pub own: bool,
    pub retracted: bool,
    pub is_muc: bool,
    pub has_reference_id: bool,
    pub has_correction_id: bool,
    pub can_pin: bool,
    pub is_pinned: bool,
    pub is_moderator: bool,
    pub failed: bool,
    pub can_retry: bool,
}

pub fn available_message_actions(ctx: MessageActionContext) -> Vec<MessageAction> {
    if ctx.failed {
        let mut actions = Vec::new();
        if ctx.can_retry {
            actions.push(MessageAction::Retry);
        }
        actions.push(MessageAction::Discard);
        return actions;
    }
    if ctx.retracted {
        return Vec::new();
    }
    let mut actions = Vec::new();
    if ctx.has_reference_id {
        actions.push(MessageAction::React);
        actions.push(MessageAction::Reply);
        actions.push(MessageAction::OpenThread);
    }
    if ctx.can_pin && ctx.has_reference_id {
        actions.push(if ctx.is_pinned {
            MessageAction::Unpin
        } else {
            MessageAction::Pin
        });
    }
    actions.push(MessageAction::CopyText);
    if ctx.own && ctx.has_correction_id {
        actions.push(MessageAction::Edit);
    }
    if ctx.own && ctx.has_reference_id {
        actions.push(MessageAction::Delete);
    }
    if ctx.is_muc && ctx.is_moderator && !ctx.own && ctx.has_reference_id {
        actions.push(MessageAction::ModeratorRemove);
    }
    actions
}

/// XEP-0492 notification decision for an incoming message.
pub fn should_notify(
    settings: &Settings,
    is_muc: bool,
    members_only: Option<bool>,
    explicit_mode: Option<WaddleNotifyMode>,
    mentioned: bool,
    window_focused_on_this_conv: bool,
) -> bool {
    if !settings.notifications || window_focused_on_this_conv {
        return false;
    }
    let mode = explicit_mode.unwrap_or_else(|| {
        if !is_muc || members_only == Some(true) {
            WaddleNotifyMode::Always
        } else if settings.rooms_mentions_only {
            WaddleNotifyMode::OnMention
        } else {
            WaddleNotifyMode::Always
        }
    });
    match mode {
        WaddleNotifyMode::Always => true,
        WaddleNotifyMode::OnMention => mentioned,
        WaddleNotifyMode::Never => false,
    }
}

#[cfg(test)]
mod tests {
    use super::{
        adapt_live_message, apply_format_edit, available_message_actions, format_display_body,
        parse_composer_markup, parse_slash_command, should_notify, spans_to_markers,
        submit_safe_form_fields, verified_stanza_id, FormatKind, MarkupIndex, MarkupSpan,
        MarkupSpanKind, MessageAction, MessageActionContext, Outbox, OutboxEntry, SlashAction,
        TypingState,
    };
    use crate::core::settings::Settings;
    use std::collections::{HashMap, HashSet};
    use std::time::{Duration, Instant};
    use waddle_xmpp_client_ffi::{
        WaddleExtensionCommandFormField, WaddleExtensionFieldType, WaddleMessage, WaddleNotifyMode,
        WaddleSafetyCategory, WaddleSafetyScore, WaddleSafetyScores, WaddleSafetyScoresFastening,
        WaddleStanzaId,
    };

    #[test]
    fn stanza_id_requires_matching_authority_and_bare_room_safety_scores() {
        assert_eq!(
            verified_stanza_id(Some("s1"), Some("room@muc.example"), "room@muc.example"),
            Some("s1".into())
        );
        assert_eq!(
            verified_stanza_id(Some("s1"), Some("spoof@evil.example"), "room@muc.example"),
            None
        );

        let mut msg = WaddleMessage {
            id: Some("m1".into()),
            from: Some("room@muc.example/mallory".into()),
            to: None,
            body: Some("hi".into()),
            subject: None,
            message_type: "groupchat".into(),
            timestamp: None,
            stanza_id: Some("s1".into()),
            stanza_id_by: Some("room@muc.example".into()),
            stanza_ids: vec![],
            origin_id: Some("o1".into()),
            replaces_id: None,
            retracts_id: None,
            retraction_id: None,
            is_retracted: false,
            moderation_target_id: Some("victim".into()),
            moderated_by: None,
            moderation_reason: None,
            reaction_target_id: None,
            reaction_emojis: vec![],
            chat_state: None,
            displayed_marker_requested: false,
            displayed_marker_id: None,
            is_muc: true,
            muc_user: false,
            muc_status_codes: vec![],
            thread: None,
            parent_thread_id: None,
            markup_spans: vec![],
            broadcast_mention: None,
            broadcast_spans: vec![],
            mention_uris: vec![],
            references: vec![],
            forum_post_kind: None,
            forum_title: None,
            is_sticker: false,
            sticker_pack: None,
            link_previews: vec![],
            pin_event: None,
            call_thread_ended: None,
            safety_scores: Some(WaddleSafetyScoresFastening {
                target_origin_id: "o1".into(),
                target_stanza_id: "s1".into(),
                target_stanza_by: "room@muc.example".into(),
                source_revision_id: "s1".into(),
                scores: WaddleSafetyScores {
                    model_version: "m1".into(),
                    scores: vec![WaddleSafetyScore {
                        category: WaddleSafetyCategory::Spam,
                        probability: 0.9,
                        taxonomy_version: "v1".into(),
                    }],
                },
            }),
            carbon: None,
            reply_to_id: None,
            reply_to_sender: None,
            reply_fallback_start: None,
            reply_fallback_end: None,
            call_thread: None,
            shared_files: vec![],
            mds_displayed: None,
            in_call_reaction: None,
            sender_display_name: None,
            call_notice: None,
        };
        let adapted = adapt_live_message(&msg, "room@muc.example", true, "me@example", Some("me"));
        assert!(adapted.moderates_id.is_none());
        assert!(adapted.safety_scores.is_none());

        // Multiple <stanza-id/> entries fall back to matching authority in `stanza_ids`.
        let multi_id = super::verified_stanza_id_from_list(
            Some("s-untrusted"),
            Some("other@example"),
            &[
                WaddleStanzaId {
                    id: "s-untrusted".into(),
                    by: "other@example".into(),
                },
                WaddleStanzaId {
                    id: "s-room".into(),
                    by: "room@muc.example".into(),
                },
            ],
            "room@muc.example",
        );
        assert_eq!(multi_id.as_deref(), Some("s-room"));

        // XEP-0448 hashes keep SHA-256 only.
        let adapted_files = super::adapt_attachments(&[waddle_xmpp_client_ffi::WaddleSharedFile {
            url: "https://cdn.example/f.enc".into(),
            name: Some("f.bin".into()),
            media_type: None,
            size: None,
            width: None,
            height: None,
            desc: None,
            disposition: "attachment".into(),
            hashes: vec![],
            encrypted: Some(waddle_xmpp_client_ffi::WaddleEncryptedFile {
                cipher: "urn:xmpp:ciphers:aes-256-gcm-nopadding:0".into(),
                key_b64: "k".into(),
                iv_b64: "i".into(),
                hashes: vec![
                    waddle_xmpp_client_ffi::WaddleEncryptedFileHash {
                        algo: "sha-512".into(),
                        value_b64: "bad".into(),
                    },
                    waddle_xmpp_client_ffi::WaddleEncryptedFileHash {
                        algo: "sha-256".into(),
                        value_b64: "good".into(),
                    },
                ],
                sources: vec![],
            }),
        }]);
        assert_eq!(
            adapted_files[0].encryption.as_ref().unwrap().sha256_b64,
            vec!["good".to_owned()]
        );

        msg.from = Some("room@muc.example".into());
        let room_msg = adapt_live_message(&msg, "room@muc.example", true, "me@example", Some("me"));
        assert_eq!(room_msg.moderates_id.as_deref(), Some("victim"));
        assert!(room_msg.safety_scores.is_some());
    }

    #[test]
    fn outbox_persists_and_reconciles_with_archive() {
        let dir = std::env::temp_dir().join(format!("waddle-outbox-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("outbox.json");
        let mut outbox = Outbox::default();
        outbox.enqueue(OutboxEntry {
            origin_id: "orig-1".into(),
            conversation_jid: "room@muc".into(),
            is_muc: true,
            thread_id: None,
            parent_thread_id: None,
            body: "hello".into(),
            reply_to_id: None,
            reply_to_sender: None,
            created_ms: 1,
        });
        outbox.save_to(&path).unwrap();
        let mut loaded = Outbox::load_from(&path);
        assert_eq!(loaded.entries().len(), 1);
        assert!(loaded.reconcile_archived(&HashSet::from(["orig-1".into()])));
        assert!(loaded.entries().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn markup_round_trips_and_blocks_secret_form_fields() {
        assert_eq!(apply_format_edit("hi", 0, 2, FormatKind::Bold), "**hi**");
        let (plain, spans) = parse_composer_markup("hello **bold** _em_");
        assert_eq!(plain, "hello bold em");
        assert_eq!(spans.len(), 2);
        let mut idx = MarkupIndex::default();
        idx.insert(
            "conv",
            "id1",
            vec![MarkupSpan {
                kind: MarkupSpanKind::Bold,
                start: 6,
                end: 10,
                uri: None,
            }],
        );
        assert_eq!(
            spans_to_markers(&plain, idx.get("conv", "id1").unwrap()),
            "hello **bold** em"
        );

        assert_eq!(
            format_display_body("Ada", "/me waves"),
            ("* Ada waves".into(), true)
        );
        assert!(matches!(
            parse_slash_command("/me waves", true, &[]),
            Some(SlashAction::Me(_))
        ));

        let submitted = submit_safe_form_fields(
            &[
                WaddleExtensionCommandFormField {
                    var: "secret".into(),
                    label: None,
                    field_type: WaddleExtensionFieldType::TextPrivate,
                    required: false,
                    blocked: true,
                    options: vec![],
                    values: vec!["x".into()],
                },
                WaddleExtensionCommandFormField {
                    var: "topic".into(),
                    label: None,
                    field_type: WaddleExtensionFieldType::TextSingle,
                    required: true,
                    blocked: false,
                    options: vec![],
                    values: vec![],
                },
            ],
            &HashMap::from([("topic".into(), vec!["poll".into()])]),
        );
        assert_eq!(submitted.len(), 1);
        assert_eq!(submitted[0].var, "topic");
    }

    #[test]
    fn typing_actions_and_notify_rules_match_spec() {
        let mut typing = TypingState::default();
        let t0 = Instant::now();
        typing.on_peer_composing("room", "Ada", t0);
        assert_eq!(
            typing.active_typers("room", t0 + Duration::from_secs(10)),
            vec!["Ada"]
        );
        assert!(typing
            .active_typers("room", t0 + Duration::from_secs(31))
            .is_empty());

        let actions = available_message_actions(MessageActionContext {
            own: true,
            retracted: false,
            is_muc: true,
            has_reference_id: true,
            has_correction_id: true,
            can_pin: true,
            is_pinned: false,
            is_moderator: true,
            failed: false,
            can_retry: false,
        });
        assert!(actions.contains(&MessageAction::Pin));
        assert!(actions.contains(&MessageAction::Edit));
        assert!(!actions.contains(&MessageAction::ModeratorRemove));

        let settings = Settings::default();
        assert!(should_notify(&settings, false, None, None, false, false));
        assert!(!should_notify(
            &settings,
            true,
            Some(false),
            None,
            false,
            false
        ));
        assert!(should_notify(
            &settings,
            true,
            Some(false),
            None,
            true,
            false
        ));
        assert!(!should_notify(
            &settings,
            false,
            None,
            Some(WaddleNotifyMode::Never),
            true,
            false
        ));
    }
}
