//! Construction of message bodies, delivery markers, reactions, and moderation stanzas.

use crate::xep::fallback::NS_FALLBACK;
use minidom::Element;
use uuid::Uuid;

use crate::error::ClientResult;
use crate::request::StanzaId;
use crate::xep::encrypted_file as xep_encrypted_file;
use crate::xep::{reply as xep_reply, thread as xep_thread};
use waddle_xmpp_core::mention_markup::{MentionSpan, MENTION_TYPE_CHANNEL};
use waddle_xmpp_core::CoreError;

use super::mentions::{resolve_typed_mentions, BroadcastMention};
use super::namespaces::{
    NS_CHAT_MARKERS, NS_CHAT_STATES, NS_CLIENT, NS_FILE_METADATA, NS_HINTS, NS_MARKUP,
    NS_MESSAGE_CORRECT, NS_MESSAGE_MODERATE, NS_MESSAGE_RETRACT, NS_MUC, NS_MUC_USER, NS_OOB,
    NS_ORIGIN_ID, NS_REACTIONS, NS_REFERENCES, NS_SFS, NS_URL_DATA, NS_WADDLE_IN_CALL,
    NS_WADDLE_LINK_PREVIEW, NS_WADDLE_MARKUP, NS_WADDLE_PIN_V0,
};
use super::parsing::payloads::validate_chat_state;
use super::types::{
    InCallReactionEmoji, InCallReactionRecipient, InCallSessionId, MarkupSpanData,
    SendMessageOptions, SharedFile,
};

/// Build an XEP-0085 chat-state message with a generated stanza identifier and optional thread.
///
/// # Errors
///
/// Returns `CoreError::BadRequest` unless `state` is active, composing, paused, inactive, or gone.
pub fn build_chat_state_message(
    to: &str,
    state: &str,
    message_type: &str,
    thread: Option<&xep_thread::ThreadRef>,
) -> ClientResult<Element> {
    let state = validate_chat_state(state)?;
    let stanza_id = Uuid::new_v4().to_string();
    let mut builder = Element::builder("message", NS_CLIENT)
        .attr(minidom::rxml::xml_ncname!("to").to_owned(), to)
        .attr(minidom::rxml::xml_ncname!("type").to_owned(), message_type)
        .attr(
            minidom::rxml::xml_ncname!("id").to_owned(),
            stanza_id.as_str(),
        )
        .append(Element::builder(state, NS_CHAT_STATES).build());
    if let Some(thread) = thread {
        builder = builder.append(xep_thread::build_thread_element(thread));
    }
    Ok(builder.build())
}

/// Build an XEP-0333 displayed marker with storage-suppression hints and optional thread.
#[must_use]
pub fn build_displayed_message(
    to: &str,
    message_id: &str,
    message_type: &str,
    thread: Option<&xep_thread::ThreadRef>,
) -> Element {
    let stanza_id = Uuid::new_v4().to_string();
    let mut builder = Element::builder("message", NS_CLIENT)
        .attr(minidom::rxml::xml_ncname!("to").to_owned(), to)
        .attr(minidom::rxml::xml_ncname!("type").to_owned(), message_type)
        .append(
            Element::builder("displayed", NS_CHAT_MARKERS)
                .attr(minidom::rxml::xml_ncname!("id").to_owned(), message_id)
                .build(),
        )
        .append(Element::builder("no-store", NS_HINTS).build())
        .append(Element::builder("no-permanent-store", NS_HINTS).build());
    if let Some(thread) = thread {
        builder = builder.append(xep_thread::build_thread_element(thread));
    }
    if should_stamp_origin_id(message_type) {
        builder = builder
            .attr(
                minidom::rxml::xml_ncname!("id").to_owned(),
                stanza_id.as_str(),
            )
            .append(build_origin_id(&stanza_id));
    }
    builder.build()
}

/// Build an XEP-0444 complete reaction update with a generated stanza/origin identifier and storage hint.
#[must_use]
pub fn build_reaction_message(
    to: &str,
    message_type: &str,
    target_id: &str,
    emojis: &[String],
    thread: Option<&xep_thread::ThreadRef>,
) -> Element {
    let stanza_id = Uuid::new_v4().to_string();
    let mut reactions = Element::builder("reactions", NS_REACTIONS)
        .attr(minidom::rxml::xml_ncname!("id").to_owned(), target_id)
        .build();
    for emoji in emojis {
        reactions.append_child(
            Element::builder("reaction", NS_REACTIONS)
                .append(emoji.as_str())
                .build(),
        );
    }

    let mut builder = Element::builder("message", NS_CLIENT)
        .attr(minidom::rxml::xml_ncname!("to").to_owned(), to)
        .attr(minidom::rxml::xml_ncname!("type").to_owned(), message_type)
        .attr(
            minidom::rxml::xml_ncname!("id").to_owned(),
            stanza_id.as_str(),
        )
        .append(build_origin_id(&stanza_id))
        .append(reactions);
    if let Some(thread) = thread {
        builder = builder.append(xep_thread::build_thread_element(thread));
    }
    builder
        .append(Element::builder("store", NS_HINTS).build())
        .build()
}

/// Build a call-session reaction addressed as chat or groupchat according to the typed recipient.
#[must_use]
pub fn build_in_call_reaction_message(
    recipient: &InCallReactionRecipient,
    sid: &InCallSessionId,
    emoji: &InCallReactionEmoji,
) -> Element {
    let to = recipient.to_jid_string();
    let mut builder = Element::builder("message", NS_CLIENT)
        .attr(minidom::rxml::xml_ncname!("to").to_owned(), to.as_str())
        .attr(
            minidom::rxml::xml_ncname!("type").to_owned(),
            recipient.message_type(),
        )
        .attr(
            minidom::rxml::xml_ncname!("id").to_owned(),
            Uuid::new_v4().to_string(),
        )
        .append(
            Element::builder("in-call", NS_WADDLE_IN_CALL)
                .attr(minidom::rxml::xml_ncname!("sid").to_owned(), sid.as_str())
                .append(
                    Element::builder("reaction", NS_WADDLE_IN_CALL)
                        .attr(
                            minidom::rxml::xml_ncname!("emoji").to_owned(),
                            emoji.as_str(),
                        )
                        .build(),
                )
                .build(),
        )
        .append(Element::builder("no-store", NS_HINTS).build());
    // XEP-0334 "No copies": "This hint MUST only be included on messages addressed
    // to full JIDs"; a room's bare JID must not carry it.
    if matches!(recipient, InCallReactionRecipient::Direct(_)) {
        builder = builder.append(Element::builder("no-copy", NS_HINTS).build());
    }
    builder.build()
}

/// Build a `<message><pinned target='…'/></message>` request for #414.
/// `to` is the room bare JID; `target_stanza_id` is the XEP-0359
/// stanza-id (`by=room`) of the message being pinned.
#[must_use]
pub fn build_pinned_message(to: &str, target_stanza_id: &str) -> Element {
    build_pin_message(to, PinMessageType::Groupchat, "pinned", target_stanza_id)
}

/// Build a 1:1 `<message type='chat'><pinned target='…'/></message>` request.
#[must_use]
pub fn build_pinned_chat_message(to: &str, target_stanza_id: &str) -> Element {
    build_pin_message(to, PinMessageType::Chat, "pinned", target_stanza_id)
}

/// Build a `<message><unpinned target='…'/></message>` request for #414.
#[must_use]
pub fn build_unpinned_message(to: &str, target_stanza_id: &str) -> Element {
    build_pin_message(to, PinMessageType::Groupchat, "unpinned", target_stanza_id)
}

/// Build a 1:1 `<message type='chat'><unpinned target='…'/></message>` request.
#[must_use]
pub fn build_unpinned_chat_message(to: &str, target_stanza_id: &str) -> Element {
    build_pin_message(to, PinMessageType::Chat, "unpinned", target_stanza_id)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PinMessageType {
    Chat,
    Groupchat,
}

impl PinMessageType {
    fn as_attr(self) -> &'static str {
        match self {
            Self::Chat => "chat",
            Self::Groupchat => "groupchat",
        }
    }
}

fn build_pin_message(
    to: &str,
    message_type: PinMessageType,
    element_name: &'static str,
    target_stanza_id: &str,
) -> Element {
    let stanza_id = Uuid::new_v4().to_string();
    Element::builder("message", NS_CLIENT)
        .attr(minidom::rxml::xml_ncname!("to").to_owned(), to)
        .attr(
            minidom::rxml::xml_ncname!("type").to_owned(),
            message_type.as_attr(),
        )
        .attr(
            minidom::rxml::xml_ncname!("id").to_owned(),
            stanza_id.as_str(),
        )
        .append(build_origin_id(&stanza_id))
        .append(
            Element::builder(element_name, NS_WADDLE_PIN_V0)
                .attr(
                    minidom::rxml::xml_ncname!("target").to_owned(),
                    target_stanza_id,
                )
                .build(),
        )
        .build()
}

/// Build an XEP-0424 retraction with a generated stanza/origin identifier and optional thread.
#[must_use]
pub fn build_retraction_message(
    to: &str,
    message_type: &str,
    retracts_id: &str,
    thread: Option<&xep_thread::ThreadRef>,
) -> Element {
    let stanza_id = Uuid::new_v4().to_string();
    let mut builder = Element::builder("message", NS_CLIENT)
        .attr(minidom::rxml::xml_ncname!("to").to_owned(), to)
        .attr(minidom::rxml::xml_ncname!("type").to_owned(), message_type)
        .attr(
            minidom::rxml::xml_ncname!("id").to_owned(),
            stanza_id.as_str(),
        )
        .append(build_origin_id(&stanza_id))
        .append(
            Element::builder("retract", NS_MESSAGE_RETRACT)
                .attr(minidom::rxml::xml_ncname!("id").to_owned(), retracts_id)
                .build(),
        )
        .append(
            Element::builder("body", NS_CLIENT)
                .append("This person attempted to retract a previous message.")
                .build(),
        )
        // XEP-0424 §Use Case: the generic body is only a fallback for
        // non-supporting clients and SHOULD be marked with a XEP-0428
        // <fallback for='urn:xmpp:message-retract:1'/> so supporting
        // receivers never render it as real content (#1267 item 1).
        .append(
            Element::builder("fallback", NS_FALLBACK)
                .attr(
                    minidom::rxml::xml_ncname!("for").to_owned(),
                    NS_MESSAGE_RETRACT,
                )
                .build(),
        );
    if let Some(thread) = thread {
        builder = builder.append(xep_thread::build_thread_element(thread));
    }
    builder
        .append(Element::builder("store", NS_HINTS).build())
        .build()
}

/// Build the XEP-0045 §7.2 room-join `<presence/>` for `room`/`nick`.
///
/// Always requests **no discussion history** (`<history maxstanzas='0'/>`,
/// XEP-0045 §7.2.15): Waddle clients hydrate room history exclusively via
/// MAM catch-up (XEP-0313), so accepting the service's default history on
/// join would deliver the same recent messages twice (#1255).
///
/// Typed-payloads rule: the occupant JID is built from a typed
/// [`jid::BareJid`] + resource (nick validation happens here, not via
/// string concatenation); an invalid nick surfaces as a bad-request error.
///
/// # Errors
///
/// Returns `CoreError::BadRequest` if `nick` cannot be used as the room JID resource.
pub fn build_muc_join_presence(room: &jid::BareJid, nick: &str) -> ClientResult<Element> {
    build_muc_join_presence_with_password(room, nick, None)
}

/// [`build_muc_join_presence`] carrying the room's entry password in
/// `<x xmlns='http://jabber.org/protocol/muc'><password/></x>` (XEP-0045
/// §7.2.1) when one is given.
///
/// # Errors
///
/// Returns `CoreError::BadRequest` if `nick` cannot be used as the room JID resource.
pub fn build_muc_join_presence_with_password(
    room: &jid::BareJid,
    nick: &str,
    password: Option<&str>,
) -> ClientResult<Element> {
    let occupant = room
        .with_resource_str(nick)
        .map_err(|err| CoreError::bad_request(Some(format!("invalid MUC nick {nick:?}: {err}"))))?;
    let mut x = Element::builder("x", NS_MUC).append(
        Element::builder("history", NS_MUC)
            .attr(minidom::rxml::xml_ncname!("maxstanzas").to_owned(), "0")
            .build(),
    );
    if let Some(password) = password {
        x = x.append(
            Element::builder("password", NS_MUC)
                .append(password)
                .build(),
        );
    }
    Ok(Element::builder("presence", NS_CLIENT)
        .attr(
            minidom::rxml::xml_ncname!("to").to_owned(),
            occupant.to_string(),
        )
        .append(x.build())
        .build())
}

/// Whether `stanza` is an XEP-0045 join presence (an `<x/>` MUC payload).
#[must_use]
pub fn is_muc_join_presence(stanza: &Element) -> bool {
    xmpp_parsers::presence::Presence::try_from(stanza.clone()).is_ok_and(|presence| {
        presence
            .payloads
            .into_iter()
            .any(|payload| xmpp_parsers::muc::Muc::try_from(payload).is_ok())
    })
}

/// Build an XEP-0425 moderation IQ-set targeting the selected message, with an optional reason.
#[must_use]
pub fn build_moderation_message(
    to: &str,
    _message_type: &str,
    target_id: &str,
    reason: Option<&str>,
) -> Element {
    let mut moderate = Element::builder("moderate", NS_MESSAGE_MODERATE)
        .attr(minidom::rxml::xml_ncname!("id").to_owned(), target_id)
        .append(Element::builder("retract", NS_MESSAGE_RETRACT).build());
    if let Some(reason) = reason {
        moderate = moderate.append(
            Element::builder("reason", NS_MESSAGE_MODERATE)
                .append(reason)
                .build(),
        );
    }

    Element::builder("iq", NS_CLIENT)
        .attr(minidom::rxml::xml_ncname!("to").to_owned(), to)
        .attr(minidom::rxml::xml_ncname!("type").to_owned(), "set")
        .attr(
            minidom::rxml::xml_ncname!("id").to_owned(),
            Uuid::new_v4().to_string(),
        )
        .append(moderate.build())
        .build()
}

/// Build an outbound message with the XEP-0308 replacement identifier attached.
///
/// # Errors
///
/// Returns a file-sharing validation error if encrypted attachments lack a plaintext hash or a non-blank ciphertext source URL. Recipient and message-type strings are retained as supplied.
pub fn build_correction_message(
    to: &str,
    message_type: &str,
    body: &str,
    replaces_id: &str,
    options: &SendMessageOptions,
) -> ClientResult<(StanzaId, Element)> {
    let (stanza_id, mut stanza) = build_outbound_message(to, message_type, body, options)?;
    stanza.append_child(
        Element::builder("replace", NS_MESSAGE_CORRECT)
            .attr(minidom::rxml::xml_ncname!("id").to_owned(), replaces_id)
            .build(),
    );
    Ok((stanza_id, stanza))
}

/// Build a `<message/>` stanza carrying the body plus any XEP payloads from
/// `options`. All XML construction goes through typed `minidom::Element`
/// builders — never `format!` — per the project XML hard rule.
///
/// # Errors
///
/// Returns a file-sharing validation error if encrypted attachments lack a plaintext hash or a non-blank ciphertext source URL. Recipient and message-type strings are retained as supplied.
pub fn build_outbound_message(
    to: &str,
    message_type: &str,
    body: &str,
    options: &SendMessageOptions,
) -> ClientResult<(StanzaId, Element)> {
    let stanza_id = match options.stanza_id.clone() {
        Some(stanza_id) => stanza_id,
        None => StanzaId::try_new(Uuid::new_v4().to_string())?,
    };
    let mut builder = Element::builder("message", NS_CLIENT)
        .attr(minidom::rxml::xml_ncname!("to").to_owned(), to)
        .attr(minidom::rxml::xml_ncname!("type").to_owned(), message_type)
        .attr(
            minidom::rxml::xml_ncname!("id").to_owned(),
            stanza_id.as_str(),
        )
        .append(Element::builder("body", NS_CLIENT).append(body).build());

    if matches!(message_type, "chat" | "groupchat") {
        builder = builder.append(build_origin_id(stanza_id.as_str()));
    }

    if options.request_displayed_marker && matches!(message_type, "chat" | "groupchat") {
        builder = builder.append(Element::builder("markable", NS_CHAT_MARKERS).build());
    }

    // XEP-0085 §5.1: content messages SHOULD carry <active/>.
    if options.chat_state_active && matches!(message_type, "chat" | "groupchat") {
        builder = builder.append(Element::builder("active", NS_CHAT_STATES).build());
    }

    // XEP-0045 §7.5: mark MUC private messages with an empty
    // `<x xmlns='http://jabber.org/protocol/muc#user'/>` so the sender's
    // other clients can classify the XEP-0280 sent-carbon copy as a MUC
    // PM (receivers MUST NOT rely on it; it is a sender-side SHOULD).
    if options.muc_pm && message_type == "chat" {
        builder = builder.append(Element::builder("x", NS_MUC_USER).build());
    }

    if let Some(subject) = options.subject.as_deref() {
        builder = builder.append(
            Element::builder("subject", NS_CLIENT)
                .append(subject)
                .build(),
        );
    }
    if let Some(marker) = options.reply.as_ref() {
        builder = builder.append(xep_reply::build_reply_element(marker));
    }
    if let Some(range) = options.fallback.as_ref() {
        builder = builder.append(xep_reply::build_fallback_element(range));
    }
    if let Some(thread) = options.thread.as_ref() {
        builder = builder.append(xep_thread::build_thread_element(thread));
    }
    let typed_mentions = options
        .mention_directory
        .as_ref()
        .map(|directory| resolve_typed_mentions(body, directory, options))
        .unwrap_or_default();
    if !options.markup_spans.is_empty() || !typed_mentions.broadcasts.is_empty() {
        let mut markups = build_markup_element(&options.markup_spans);
        // XEP-0513 `#channel` mentions share the XEP-0394 `<markup/>`: the
        // `<mention/>` child sits inside a `<span/>` over the `@label` token.
        for broadcast in &typed_mentions.broadcasts {
            markups.append_child(
                MentionSpan {
                    begin: Some(broadcast.begin),
                    end: Some(broadcast.end),
                    mentions: Some(MENTION_TYPE_CHANNEL.to_string()),
                    active: broadcast.kind == BroadcastMention::Here,
                    ..MentionSpan::default()
                }
                .to_span_element(),
            );
        }
        builder = builder.append(markups);
    }
    for reference in options.references.iter().chain(&typed_mentions.references) {
        // XEP-0372 §3.1: `begin` and `end` are OPTIONAL. They MUST be present
        // when the reference points at a substring of the body, and MUST be
        // absent when no body position applies (e.g. anchor-only references
        // to a previous message). Treat (0, 0) as the "no position" sentinel
        // so anchor-only / future use cases can travel cleanly on the wire
        // without emitting `begin="0" end="0"` (which a conformant receiver
        // would interpret as a 0-length annotation at body offset 0).
        let mut ref_builder = Element::builder("reference", NS_REFERENCES)
            .attr(
                minidom::rxml::xml_ncname!("type").to_owned(),
                reference.ref_type.as_str(),
            )
            .attr(
                minidom::rxml::xml_ncname!("uri").to_owned(),
                reference.uri.as_str(),
            );
        if reference.begin != 0 || reference.end != 0 {
            ref_builder = ref_builder
                .attr(
                    minidom::rxml::xml_ncname!("begin").to_owned(),
                    reference.begin.to_string(),
                )
                .attr(
                    minidom::rxml::xml_ncname!("end").to_owned(),
                    reference.end.to_string(),
                );
        }
        if let Some(anchor) = reference.anchor.as_deref() {
            ref_builder = ref_builder.attr(minidom::rxml::xml_ncname!("anchor").to_owned(), anchor);
        }
        builder = builder.append(ref_builder.build());
    }
    // XEP-0447 (multiple files): "It MUST add an id attribute with differing
    // values to each of these <file-sharing/> elements."
    let multiple_files = options.shared_files.len() > 1;
    for (index, file) in options.shared_files.iter().enumerate() {
        let mut file_sharing = build_file_sharing_element(file)?;
        if multiple_files {
            file_sharing.set_attr(
                minidom::rxml::Namespace::NONE,
                minidom::rxml::xml_ncname!("id").to_owned(),
                format!("sfs-{index}"),
            );
        }
        builder = builder.append(file_sharing);
    }
    // XEP-0447: for a single file whose `<url-data/>` is one URL, adding a
    // XEP-0066 x-oob reference is RECOMMENDED for legacy clients. Encrypted
    // shares expose no plaintext URL, so they get none. When the body is just
    // that URL it is only a fallback for `<file-sharing/>` and MUST carry a
    // XEP-0428 `<fallback for='urn:xmpp:sfs:0'/>` indicator.
    if let [file] = options.shared_files.as_slice() {
        let url = file.url.trim();
        if file.encrypted.is_none() && !url.is_empty() {
            builder = builder.append(
                Element::builder("x", NS_OOB)
                    .append(Element::builder("url", NS_OOB).append(url).build())
                    .build(),
            );
            if body.trim() == url {
                builder = builder.append(
                    Element::builder("fallback", NS_FALLBACK)
                        .attr(minidom::rxml::xml_ncname!("for").to_owned(), NS_SFS)
                        .build(),
                );
            }
        }
    }
    // XEP-0449: mark the message as a sticker. The marker travels
    // alongside the XEP-0447 file-sharing payload built above.
    if let Some(sticker) = options.sticker.as_ref() {
        builder = builder.append(crate::stickers::build_sticker_marker_element(sticker));
    }
    if let Some(token) = options.link_preview_token.as_ref() {
        builder = builder.append(
            Element::builder("preview-request", NS_WADDLE_LINK_PREVIEW)
                .attr(
                    minidom::rxml::xml_ncname!("token").to_owned(),
                    token.as_str(),
                )
                .build(),
        );
    }
    Ok((stanza_id, builder.build()))
}

fn should_stamp_origin_id(message_type: &str) -> bool {
    matches!(message_type, "chat" | "groupchat")
}

fn build_origin_id(stanza_id: &str) -> Element {
    Element::builder("origin-id", NS_ORIGIN_ID)
        .attr(minidom::rxml::xml_ncname!("id").to_owned(), stanza_id)
        .build()
}

/// Build XEP-0447 file metadata and sources, nesting XEP-0448 encryption metadata when supplied.
///
/// # Errors
///
/// Returns `CoreError::BadRequest` if an encrypted file lacks a plaintext content hash, has no non-blank ciphertext source URL, or its `size` disagrees with the encrypted envelope's `plaintext_size`.
pub fn build_file_sharing_element(file: &SharedFile) -> ClientResult<Element> {
    // XEP-0448 §2.1: for encrypted transfers the `<file/>` metadata MUST
    // carry at least one plaintext `<hash/>` so recipients can verify the
    // decrypted content. Refuse to build a non-conformant send.
    if file.encrypted.is_some() && file.hashes.is_empty() {
        return Err(CoreError::bad_request(Some(
            "encrypted shared file requires a plaintext <hash/> in its file metadata".to_string(),
        ))
        .into());
    }
    let mut file_sharing = Element::builder("file-sharing", NS_SFS)
        .attr(
            minidom::rxml::xml_ncname!("disposition").to_owned(),
            file.disposition.as_str(),
        )
        .build();

    let mut metadata = Element::builder("file", NS_FILE_METADATA).build();
    if let Some(media_type) = file.media_type.as_deref() {
        metadata.append_child(
            Element::builder("media-type", NS_FILE_METADATA)
                .append(media_type)
                .build(),
        );
    }
    if let Some(name) = file.name.as_deref() {
        metadata.append_child(
            Element::builder("name", NS_FILE_METADATA)
                .append(name)
                .build(),
        );
    }
    // XEP-0448 §2.1: `<size/>` is REQUIRED for encrypted sends; the envelope
    // carries it as a mandatory field, so it cannot be omitted.
    let size = match (file.encrypted.as_ref(), file.size) {
        (Some(encrypted), Some(size)) if size != encrypted.plaintext_size => {
            return Err(CoreError::bad_request(Some(
                "encrypted shared file size must equal the encrypted plaintext size".to_string(),
            ))
            .into());
        }
        (Some(encrypted), _) => Some(encrypted.plaintext_size),
        (None, size) => size,
    };
    if let Some(size) = size {
        metadata.append_child(
            Element::builder("size", NS_FILE_METADATA)
                .append(size.to_string())
                .build(),
        );
    }
    if let Some(width) = file.width {
        metadata.append_child(
            Element::builder("width", NS_FILE_METADATA)
                .append(width.to_string())
                .build(),
        );
    }
    if let Some(height) = file.height {
        metadata.append_child(
            Element::builder("height", NS_FILE_METADATA)
                .append(height.to_string())
                .build(),
        );
    }
    // XEP-0446 lang-less textual fallback — mandatory for XEP-0449
    // sticker files so non-supporting clients render the emoji.
    if let Some(desc) = file.desc.as_deref() {
        metadata.append_child(
            Element::builder("desc", NS_FILE_METADATA)
                .append(desc)
                .build(),
        );
    }
    // XEP-0300 content hashes of the plaintext file (XEP-0446 §hash).
    for hash in &file.hashes {
        metadata.append_child(crate::stickers::build_hash_element(hash));
    }
    file_sharing.append_child(metadata);

    let mut sources = Element::builder("sources", NS_SFS).build();
    if let Some(encrypted) = file.encrypted.as_ref() {
        let encrypted_with_source;
        let mut sources_for_encrypted: Vec<String> = encrypted
            .sources
            .iter()
            .map(|source| source.trim())
            .filter(|source| !source.is_empty())
            .map(ToOwned::to_owned)
            .collect();
        let primary_source = file.url.trim();
        if !primary_source.is_empty() {
            sources_for_encrypted.retain(|source| source != primary_source);
            sources_for_encrypted.insert(0, primary_source.to_owned());
        }
        if sources_for_encrypted.is_empty() {
            return Err(CoreError::bad_request(Some(
                "encrypted shared file requires a ciphertext source URL".to_string(),
            ))
            .into());
        }
        let encrypted = if sources_for_encrypted == encrypted.sources {
            encrypted
        } else {
            encrypted_with_source = xep_encrypted_file::EncryptedFile {
                sources: sources_for_encrypted,
                ..encrypted.clone()
            };
            &encrypted_with_source
        };
        if let Some(encrypted_el) = xep_encrypted_file::build_encrypted_element(encrypted) {
            sources.append_child(encrypted_el);
        }
    } else {
        sources.append_child(
            Element::builder("url-data", NS_URL_DATA)
                .attr(
                    minidom::rxml::xml_ncname!("target").to_owned(),
                    file.url.as_str(),
                )
                .build(),
        );
    }
    file_sharing.append_child(sources);
    Ok(file_sharing)
}

/// Inline style child element name for a span type, per XEP-0394 §3.
fn inline_style_child(span_type: &str) -> Option<&'static str> {
    match span_type {
        "bold" => Some("strong"),
        "italic" => Some("emphasis"),
        "strikethrough" => Some("deleted"),
        "code" => Some("code"),
        _ => None,
    }
}

fn markup_range_element(name: &str, ns: &str, start: u32, end: u32) -> minidom::ElementBuilder {
    Element::builder(name, ns)
        .attr(
            minidom::rxml::xml_ncname!("start").to_owned(),
            start.to_string(),
        )
        .attr(
            minidom::rxml::xml_ncname!("end").to_owned(),
            end.to_string(),
        )
}

/// Build `<markup xmlns='urn:xmpp:markup:0'/>` from flat span data.
///
/// XEP-0394: "Spans MUST NOT overlap with each other." Inline styles that share
/// a range are therefore emitted as ONE `<span/>` carrying one child element per
/// style, never as several spans over the same range. Block-level `<bcode/>` and
/// `<bquote/>` are siblings of `<span/>`. Links are not defined by XEP-0394 and
/// use `<span/>` in `urn:waddle:markup:0`.
fn build_markup_element(spans: &[MarkupSpanData]) -> Element {
    enum Entry {
        Inline((u32, u32), Vec<&'static str>),
        Other(Element),
    }
    let mut entries: Vec<Entry> = Vec::new();
    for span in spans {
        if let Some(child) = inline_style_child(span.span_type.as_str()) {
            let key = (span.start, span.end);
            let existing = entries.iter_mut().find_map(|entry| match entry {
                Entry::Inline(range, styles) if *range == key => Some(styles),
                _ => None,
            });
            match existing {
                Some(styles) => {
                    if !styles.contains(&child) {
                        styles.push(child);
                    }
                }
                None => entries.push(Entry::Inline(key, vec![child])),
            }
            continue;
        }
        let el = match span.span_type.as_str() {
            "code_block" => markup_range_element("bcode", NS_MARKUP, span.start, span.end).build(),
            "blockquote" => markup_range_element("bquote", NS_MARKUP, span.start, span.end).build(),
            "link" => {
                let mut b = markup_range_element("span", NS_WADDLE_MARKUP, span.start, span.end);
                if let Some(uri) = &span.uri {
                    b = b.attr(minidom::rxml::xml_ncname!("uri").to_owned(), uri);
                }
                b.build()
            }
            _ => continue,
        };
        entries.push(Entry::Other(el));
    }
    let mut markups = Element::builder("markup", NS_MARKUP).build();
    for entry in entries {
        match entry {
            Entry::Inline((start, end), styles) => {
                let mut el = markup_range_element("span", NS_MARKUP, start, end).build();
                for style in styles {
                    el.append_child(Element::builder(style, NS_MARKUP).build());
                }
                markups.append_child(el);
            }
            Entry::Other(el) => {
                markups.append_child(el);
            }
        }
    }
    markups
}
