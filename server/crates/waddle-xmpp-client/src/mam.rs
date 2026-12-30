//! MAM (XEP-0313) history queries for room and DM history.
//!
//! Exposes MAM parsers and page types for every build. With the `native`
//! feature enabled, also implements the MAM query helper on the native client
//! handle to send IQ queries, collect result stanzas, and return a structured
//! [`MamPage`] when the server signals completion via `<fin/>`.

use crate::messaging::InboundCallEvent;
use crate::messaging::InboundMessage;
use chrono::{DateTime, Utc};
use jid::BareJid;
use minidom::Element;
use waddle_xmpp_core::mam::{
    ThreadId, DELAY_NS, FORWARD_NS, FULLTEXT_MAM_FIELD, MAM_NS, RSM_NS, STANZA_ID_FILTER_FIELD,
    WADDLE_MAM_THREAD_FIELD,
};
use waddle_xmpp_core::xep0359::{OriginId, StanzaId as StableStanzaId, NS_SID as XEP0359_NS};

use std::collections::HashSet;
#[cfg(all(feature = "native", not(target_arch = "wasm32")))]
use std::time::Duration;
#[cfg(all(feature = "native", not(target_arch = "wasm32")))]
use tokio::sync::broadcast;
#[cfg(all(feature = "native", not(target_arch = "wasm32")))]
use tokio::time::timeout;
use uuid::Uuid;
use xmpp_parsers::data_forms::{DataForm, DataFormType, FieldType};
use xmpp_parsers::iq::Iq;

#[cfg(all(feature = "native", not(target_arch = "wasm32")))]
use crate::client::ClientHandle;
#[cfg(all(feature = "native", not(target_arch = "wasm32")))]
use crate::error::{ClientError, ClientResult};
#[cfg(all(feature = "native", not(target_arch = "wasm32")))]
use crate::event::ClientEvent;

const CLIENT_NS: &str = "jabber:client";
const DATA_FORMS_NS: &str = "jabber:x:data";
const NS_MUC_USER: &str = "http://jabber.org/protocol/muc#user";
/// Protocol token `start`.
pub const MAM_START_FIELD: &str = "start";
/// Protocol token `end`.
pub const MAM_END_FIELD: &str = "end";

/// A page of archived messages plus RSM pagination info.
#[derive(Debug, Clone)]
pub struct MamPage {
    /// Messages returned in archive or observation order.
    pub messages: Vec<ArchivedMessage>,
    /// Result-set management pagination metadata.
    pub rsm: RsmPageInfo,
    /// Identifier of the query associated with this value.
    pub query_id: String,
    /// True when the server sent `<fin complete='true'/>`.
    pub is_complete: bool,
}

impl MamPage {
    /// Some archives silently ignore unknown filters. Only infer the thread
    /// of a scrubbed XEP-0424 tombstone after the queried room confirms the
    /// Waddle thread field in its XEP-0313 query form. Keep the original page
    /// on discovery failure, without changing the forwarded stanza.
    pub async fn with_room_thread_context<F, E>(
        mut self,
        room: &BareJid,
        thread: &ThreadId,
        send_iq: impl FnOnce(Element) -> F,
    ) -> Self
    where
        F: std::future::Future<Output = Result<Element, E>>,
    {
        let needs_context = |message: &ArchivedMessage| {
            // Neither a root (matched by archive ID or wire ID) nor a
            // removed correction is a separate reply.
            message.thread.is_none()
                && message.mam_id != thread.as_str()
                && message.id.as_ref().map(ArchivedMessageId::as_str) != Some(thread.as_str())
                && message
                    .payload
                    .message
                    .as_ref()
                    .is_some_and(|m| m.is_retracted && m.replaces_id.is_none())
        };
        if !self.messages.iter().any(needs_context) {
            return self;
        }

        let id = Uuid::new_v4().to_string();
        let request = Iq::Get {
            from: None,
            to: Some(room.clone().into()),
            id: id.clone(),
            payload: Element::builder("query", MAM_NS).build(),
        };
        let Ok(response) = send_iq(request.into()).await else {
            return self;
        };
        if supports_room_thread_filter(response, room, &id) {
            for message in self.messages.iter_mut().filter(|m| needs_context(m)) {
                message.thread = Some(thread.as_str().to_owned());
            }
        }
        self
    }
}

fn supports_room_thread_filter(response: Element, room: &BareJid, request_id: &str) -> bool {
    let Ok(Iq::Result {
        from: Some(from),
        id,
        payload: Some(mut query),
        ..
    }) = Iq::try_from(response)
    else {
        return false;
    };
    if id != request_id || from != *room || !query.is("query", MAM_NS) {
        return false;
    }
    let Some(form) = query
        .remove_child("x", DATA_FORMS_NS)
        .and_then(|x| DataForm::try_from(x).ok())
    else {
        return false;
    };
    form.type_ == DataFormType::Form
        && form.form_type() == Some(MAM_NS)
        && form.fields.iter().any(|field| {
            field.var.as_deref() == Some(WADDLE_MAM_THREAD_FIELD)
                && field.type_ == FieldType::TextSingle
        })
}

/// One archived message unwrapped from a MAM result stanza.
#[derive(Debug, Clone, PartialEq)]
pub struct ArchivedMessage {
    /// Identifier of the mam associated with this value.
    pub mam_id: String,
    /// Identifier of the query associated with this value.
    pub query_id: Option<String>,
    /// Bare JID of the entity that sent the result wrapper (`from` on the outer
    /// `<message/>`), or `None` when the stanza carried no `from`, which
    /// means the user's own account.
    pub archive: Option<String>,
    /// Inner forwarded `<message id='...'/>` value.
    pub id: Option<ArchivedMessageId>,
    /// Identifier used for stanza correlation.
    pub stanza_id: Option<StableStanzaId>,
    /// XEP-0359 `<origin-id/>` from the inner forwarded message.
    pub origin_id: Option<OriginId>,
    /// Timestamp associated with the message or event.
    pub timestamp: Option<DateTime<Utc>>,
    /// XMPP address of the sender.
    pub from: Option<String>,
    /// XMPP address of the recipient.
    pub to: Option<String>,
    /// XMPP message type used to route this message.
    pub message_type: String,
    /// Text body of the message.
    pub body: Option<String>,
    /// Conversation thread identifier.
    pub thread: Option<String>,
    /// All valid XEP-0359 stanza IDs embedded in the inner message.
    pub stanza_ids: Vec<StableStanzaId>,
    /// XEP-0201 nested-thread parent. Populated from the `parent`
    /// attribute on the inner `<thread/>` element via the canonical
    /// `crate::xep::thread::parse_thread` helper. `None` for root
    /// threads or messages without a `<thread/>`.
    pub parent_thread_id: Option<String>,
    /// XEP-0045 MUC real JID from archived `<x><item jid='...'/></x>` payloads.
    pub author_real_jid: Option<String>,
    /// Raw inner `<message>` element for full parsing by the messaging module.
    pub inner: Element,
    /// Typed payload parsed once at the MAM boundary.
    pub payload: ArchivedPayload,
}

#[derive(Debug, Clone, PartialEq, Default)]
/// Message and call payloads parsed once from the inner MAM message.
pub struct ArchivedPayload {
    /// Parsed message content, when the archive entry contains a supported message.
    pub message: Option<Box<InboundMessage>>,
    /// Parsed call-control payload carried by the message.
    pub call: Option<Box<InboundCallEvent>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
/// Non-empty identifier text used by history APIs.
///
/// In [`ArchivedMessage::id`], this wraps the sender-chosen inner message ID,
/// not the archive-assigned [`ArchivedMessage::mam_id`]. When constructing a
/// pagination cursor, wrap the archive's result ID explicitly.
pub struct ArchivedMessageId(String);

impl ArchivedMessageId {
    /// Wrap non-empty identifier text without inferring its source or authority.
    #[must_use]
    pub fn try_new(id: impl Into<String>) -> Option<Self> {
        let id = id.into();
        if id.is_empty() {
            None
        } else {
            Some(Self(id))
        }
    }

    /// Borrow the stored text without allocating.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for ArchivedMessageId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// RSM (XEP-0059) pagination info from a MAM `<fin/>`.
#[derive(Debug, Clone, Default)]
pub struct RsmPageInfo {
    /// First archive identifier in this page.
    pub first: Option<String>,
    /// Last archive identifier in this page.
    pub last: Option<String>,
    /// Number of entries or operations represented by this value.
    pub count: Option<u32>,
    /// Zero-based index of the first result in the full result set.
    pub index: Option<u32>,
    /// Whether the archive reports that this is the final page.
    pub is_complete: bool,
}

// ── Extension trait ──────────────────────────────────────────────────────────

#[cfg(all(feature = "native", not(target_arch = "wasm32")))]
/// Native client operations that collect streamed MAM history and search pages.
pub trait MamExt {
    /// Fetch archived messages for a MUC room.
    ///
    /// # Errors
    ///
    /// Propagates IQ timeout, disconnection, stanza-error, or transport failures during the archive query; malformed streamed messages are ignored.
    fn fetch_room_history<'a>(
        &'a self,
        room_jid: &'a str,
        max: u32,
        before: Option<&'a str>,
    ) -> impl std::future::Future<Output = ClientResult<MamPage>> + Send + 'a;

    /// Fetch archived messages for a 1:1 DM conversation.
    ///
    /// # Errors
    ///
    /// Propagates IQ timeout, disconnection, stanza-error, or transport failures during the archive query; malformed streamed messages are ignored.
    fn fetch_dm_history<'a>(
        &'a self,
        peer_jid: &'a str,
        max: u32,
        before: Option<&'a str>,
    ) -> impl std::future::Future<Output = ClientResult<MamPage>> + Send + 'a;

    /// Fetch one room thread's archived replies: the room archive filtered
    /// by the Waddle MAM thread field. `before = None` requests the newest
    /// page, like [`MamExt::fetch_room_history`].
    ///
    /// # Errors
    ///
    /// Propagates IQ timeout, disconnection, stanza-error, or transport failures during the archive query; malformed streamed messages are ignored.
    fn fetch_room_history_by_thread<'a>(
        &'a self,
        room: &'a BareJid,
        thread: &'a ThreadId,
        max: u32,
        before: Option<&'a ArchivedMessageId>,
    ) -> impl std::future::Future<Output = ClientResult<MamPage>> + Send + 'a;

    /// Full-text search of a MUC room archive via the XEP-0313 extended
    /// form field `{urn:xmpp:fulltext:0}fulltext` (Clark notation per
    /// XEP-0068). Returns the newest matching page first.
    ///
    /// # Errors
    ///
    /// Propagates IQ timeout, disconnection, stanza-error, or transport failures during the archive query; malformed streamed messages are ignored.
    fn search_room_history<'a>(
        &'a self,
        room_jid: &'a str,
        query: &'a str,
        max: u32,
    ) -> impl std::future::Future<Output = ClientResult<MamPage>> + Send + 'a;

    /// Full-text search of the account's personal archive, filtered to a
    /// 1:1 peer via the standard `with` field plus the
    /// `{urn:xmpp:fulltext:0}fulltext` extended form field. The archive
    /// address is the session's bound bare JID.
    ///
    /// # Errors
    ///
    /// Propagates IQ timeout, disconnection, stanza-error, or transport failures during the archive query; malformed streamed messages are ignored.
    fn search_dm_history<'a>(
        &'a self,
        peer_jid: &'a str,
        query: &'a str,
        max: u32,
    ) -> impl std::future::Future<Output = ClientResult<MamPage>> + Send + 'a;
}

#[cfg(all(feature = "native", not(target_arch = "wasm32")))]
impl MamExt for ClientHandle {
    async fn fetch_room_history(
        &self,
        room_jid: &str,
        max: u32,
        before: Option<&str>,
    ) -> ClientResult<MamPage> {
        let query_id = Uuid::new_v4().to_string();
        let iq_id = Uuid::new_v4().to_string();

        let iq = build_mam_iq(&iq_id, &query_id, max, before, None, Some(room_jid));
        run_mam_query(self, iq, &query_id).await
    }

    async fn fetch_dm_history(
        &self,
        peer_jid: &str,
        max: u32,
        before: Option<&str>,
    ) -> ClientResult<MamPage> {
        let query_id = Uuid::new_v4().to_string();
        let iq_id = Uuid::new_v4().to_string();

        let iq = build_mam_iq(&iq_id, &query_id, max, before, Some(peer_jid), None);
        run_mam_query(self, iq, &query_id).await
    }

    async fn fetch_room_history_by_thread(
        &self,
        room: &BareJid,
        thread: &ThreadId,
        max: u32,
        before: Option<&ArchivedMessageId>,
    ) -> ClientResult<MamPage> {
        let query_id = Uuid::new_v4().to_string();
        let iq_id = Uuid::new_v4().to_string();

        let iq = build_room_thread_history_iq(&iq_id, &query_id, max, room, thread, before);
        let page = run_mam_query(self, iq, &query_id).await?;
        Ok(page
            .with_room_thread_context(room, thread, |iq| self.send_iq(iq))
            .await)
    }

    async fn search_room_history(
        &self,
        room_jid: &str,
        query: &str,
        max: u32,
    ) -> ClientResult<MamPage> {
        let query_id = Uuid::new_v4().to_string();
        let iq_id = Uuid::new_v4().to_string();

        let iq = build_room_search_history_iq(&iq_id, &query_id, max, room_jid, query);
        run_mam_query(self, iq, &query_id).await
    }

    async fn search_dm_history(
        &self,
        peer_jid: &str,
        query: &str,
        max: u32,
    ) -> ClientResult<MamPage> {
        // The personal archive lives at the account's bare JID: address the
        // query with the session's bound JID (RFC 6120 resource binding),
        // mirroring how the WASM client targets its configured account JID.
        let account_jid = self
            .snapshot()
            .binding
            .map(|binding| binding.jid.to_bare())
            .ok_or(ClientError::Disconnected)?;
        let query_id = Uuid::new_v4().to_string();
        let iq_id = Uuid::new_v4().to_string();

        let iq = build_dm_search_history_iq(
            &iq_id,
            &query_id,
            max,
            account_jid.as_str(),
            peer_jid,
            query,
        );
        run_mam_query(self, iq, &query_id).await
    }
}

// ── Internal helpers ─────────────────────────────────────────────────────────

/// Builder for a MAM query IQ. Each `with_*` setter is chainable;
/// `build()` emits the final `<iq>` element.
pub struct MamIqBuilder<'a> {
    iq_id: &'a str,
    query_id: &'a str,
    max: u32,
    before: Option<&'a str>,
    after: Option<&'a str>,
    with_jid: Option<&'a str>,
    to_jid: Option<&'a str>,
    thread_id: Option<&'a str>,
    fulltext: Option<&'a str>,
    start: Option<&'a str>,
    end: Option<&'a str>,
    stanza_ids: Option<&'a [&'a str]>,
}

impl<'a> MamIqBuilder<'a> {
    /// New builder with required fields. All other fields default to `None`.
    #[must_use]
    pub fn new(iq_id: &'a str, query_id: &'a str, max: u32) -> Self {
        Self {
            iq_id,
            query_id,
            max,
            before: None,
            after: None,
            with_jid: None,
            to_jid: None,
            thread_id: None,
            fulltext: None,
            start: None,
            end: None,
            stanza_ids: None,
        }
    }

    /// Set the RSM cursor selecting results before the supplied archive identifier.
    #[must_use]
    pub fn before(mut self, value: &'a str) -> Self {
        self.before = Some(value);
        self
    }

    /// Set the RSM cursor selecting results after the supplied archive identifier.
    #[must_use]
    pub fn after(mut self, value: &'a str) -> Self {
        self.after = Some(value);
        self
    }

    /// Set the jid and return the updated value.
    #[must_use]
    pub fn with_jid(mut self, value: &'a str) -> Self {
        self.with_jid = Some(value);
        self
    }

    /// Set the archive service or room receiving the MAM query.
    #[must_use]
    pub fn to_jid(mut self, value: &'a str) -> Self {
        self.to_jid = Some(value);
        self
    }

    /// Restrict the MAM query to the supplied conversation thread.
    #[must_use]
    pub fn thread_id(mut self, value: &'a str) -> Self {
        self.thread_id = Some(value);
        self
    }

    /// Set the full-text search expression for the archive query.
    #[must_use]
    pub fn fulltext(mut self, value: &'a str) -> Self {
        self.fulltext = Some(value);
        self
    }

    /// Set the inclusive lower timestamp bound for the archive query.
    #[must_use]
    pub fn start(mut self, value: &'a str) -> Self {
        self.start = Some(value);
        self
    }

    /// Set the inclusive upper timestamp bound for the archive query.
    #[must_use]
    pub fn end(mut self, value: &'a str) -> Self {
        self.end = Some(value);
        self
    }

    /// Restrict the archive query to the supplied stanza identifiers.
    #[must_use]
    pub fn stanza_ids(mut self, value: &'a [&'a str]) -> Self {
        self.stanza_ids = Some(value);
        self
    }

    /// Build the `<iq>` element.
    #[must_use]
    pub fn build(self) -> Element {
        let mut rsm = Element::builder("set", RSM_NS).append(
            Element::builder("max", RSM_NS)
                .append(self.max.to_string())
                .build(),
        );
        if let Some(before) = self.before {
            rsm = rsm.append(Element::builder("before", RSM_NS).append(before).build());
        }
        if let Some(after) = self.after {
            rsm = rsm.append(Element::builder("after", RSM_NS).append(after).build());
        }

        let mut form = Element::builder("x", DATA_FORMS_NS)
            .attr(minidom::rxml::xml_ncname!("type").to_owned(), "submit")
            .append(
                Element::builder("field", DATA_FORMS_NS)
                    .attr(minidom::rxml::xml_ncname!("var").to_owned(), "FORM_TYPE")
                    .attr(minidom::rxml::xml_ncname!("type").to_owned(), "hidden")
                    .append(
                        Element::builder("value", DATA_FORMS_NS)
                            .append(MAM_NS)
                            .build(),
                    )
                    .build(),
            );
        if let Some(with_jid) = self.with_jid {
            form = form.append(build_form_field("with", with_jid));
        }
        if let Some(thread_id) = self.thread_id {
            form = form.append(build_form_field(WADDLE_MAM_THREAD_FIELD, thread_id));
        }
        if let Some(fulltext) = self.fulltext {
            form = form.append(build_form_field(FULLTEXT_MAM_FIELD, fulltext));
        }
        if let Some(start) = self.start {
            form = form.append(build_form_field(MAM_START_FIELD, start));
        }
        if let Some(end) = self.end {
            form = form.append(build_form_field(MAM_END_FIELD, end));
        }
        if let Some(stanza_ids) = self.stanza_ids {
            if !stanza_ids.is_empty() {
                let mut field = Element::builder("field", DATA_FORMS_NS)
                    .attr(
                        minidom::rxml::xml_ncname!("var").to_owned(),
                        STANZA_ID_FILTER_FIELD,
                    )
                    .attr(minidom::rxml::xml_ncname!("type").to_owned(), "text-multi");
                for id in stanza_ids {
                    field =
                        field.append(Element::builder("value", DATA_FORMS_NS).append(*id).build());
                }
                form = form.append(field.build());
            }
        }

        let query = Element::builder("query", MAM_NS)
            .attr(
                minidom::rxml::xml_ncname!("queryid").to_owned(),
                self.query_id,
            )
            .append(form.build())
            .append(rsm.build())
            .build();

        let mut iq = Element::builder("iq", CLIENT_NS)
            .attr(minidom::rxml::xml_ncname!("type").to_owned(), "set")
            .attr(minidom::rxml::xml_ncname!("id").to_owned(), self.iq_id)
            .append(query);
        if let Some(to_jid) = self.to_jid {
            iq = iq.attr(minidom::rxml::xml_ncname!("to").to_owned(), to_jid);
        }
        iq.build()
    }
}

/// Build a MAM query IQ element.
///
/// * `with_jid` — set as the `<with>` data form field (DM queries).
/// * `to_jid`   — set as the `to` attribute on the IQ (room queries).
#[must_use]
pub fn build_mam_iq(
    iq_id: &str,
    query_id: &str,
    max: u32,
    before: Option<&str>,
    with_jid: Option<&str>,
    to_jid: Option<&str>,
) -> Element {
    let mut builder = MamIqBuilder::new(iq_id, query_id, max).before(before.unwrap_or(""));
    if let Some(value) = with_jid {
        builder = builder.with_jid(value);
    }
    if let Some(value) = to_jid {
        builder = builder.to_jid(value);
    }
    builder.build()
}

/// Build a thread-filtered room-archive query IQ: targets the room archive
/// (`to=room`) with the Waddle MAM thread field. A missing cursor becomes an
/// empty `<before/>`, which XEP-0059 §2.5 reads as "the last page", so the
/// newest replies come back first; omitting it would return the oldest page.
#[must_use]
pub fn build_room_thread_history_iq(
    iq_id: &str,
    query_id: &str,
    max: u32,
    room: &BareJid,
    thread: &ThreadId,
    before: Option<&ArchivedMessageId>,
) -> Element {
    MamIqBuilder::new(iq_id, query_id, max)
        .to_jid(room.as_str())
        .thread_id(thread.as_str())
        .before(before.map_or("", ArchivedMessageId::as_str))
        .build()
}

/// Build a full-text room-archive search IQ: targets the room archive
/// (`to=room`) with the `{urn:xmpp:fulltext:0}fulltext` extended form field
/// and an empty `<before/>` so the server pages backward from the newest
/// match (XEP-0059 §2.5 / XEP-0313 §4.3).
#[must_use]
pub fn build_room_search_history_iq(
    iq_id: &str,
    query_id: &str,
    max: u32,
    room_jid: &str,
    query: &str,
) -> Element {
    MamIqBuilder::new(iq_id, query_id, max)
        .before("")
        .to_jid(room_jid)
        .fulltext(query)
        .build()
}

/// Build a full-text DM search IQ against the account's personal archive
/// (`to=account`), constrained to the peer via the standard `with` field
/// plus the `{urn:xmpp:fulltext:0}fulltext` extended form field. An empty
/// `<before/>` requests the newest matching page first.
#[must_use]
pub fn build_dm_search_history_iq(
    iq_id: &str,
    query_id: &str,
    max: u32,
    account_jid: &str,
    peer_jid: &str,
    query: &str,
) -> Element {
    MamIqBuilder::new(iq_id, query_id, max)
        .before("")
        .to_jid(account_jid)
        .with_jid(peer_jid)
        .fulltext(query)
        .build()
}

fn build_form_field(var: &str, value: &str) -> Element {
    Element::builder("field", DATA_FORMS_NS)
        .attr(minidom::rxml::xml_ncname!("var").to_owned(), var)
        .append(
            Element::builder("value", DATA_FORMS_NS)
                .append(value)
                .build(),
        )
        .build()
}

fn bare_jid(value: &str) -> &str {
    value.split('/').next().unwrap_or(value)
}

fn parse_archived_author_real_jid(inner: &Element) -> Option<String> {
    inner
        .get_child("x", NS_MUC_USER)
        .and_then(|payload| payload.get_child("item", NS_MUC_USER))
        .and_then(|item| item.attr("jid"))
        .map(|jid| bare_jid(jid).to_string())
}

/// Accumulates MAM results for one query: keeps only results that come from
/// the queried archive and carry this query's `queryid`, and drops duplicates
/// by `mam_id` (XEP-0198 §5 leaves weeding out resume-replayed duplicates to
/// the recipient). XEP-0313 Security Considerations (Sender Impersonation): "A client MUST verify the source of MAM
/// query results against an open query (i.e. checking the stanza 'from'
/// matches the entity that was queried) and MUST either ignore or otherwise
/// disregard ... unsolicited results". Every collection path — both arms of
/// the native `run_mam_query` and the WASM driver's pending query — delegates
/// to one instance per query, so the verification and dedup state cannot
/// diverge between them.
pub struct MamResultCollector {
    query_id: String,
    archive: Option<String>,
    account: Option<String>,
    seen_mam_ids: HashSet<String>,
    messages: Vec<ArchivedMessage>,
}

impl MamResultCollector {
    /// Create a collector for one query with no accumulated messages.
    ///
    /// `queried` is the `to` address of the query IQ (`None` when omitted),
    /// and `account` the session's own bare JID. An omitted `to` addresses
    /// the user's own archive, and a result without `from` is likewise
    /// attributed to the own account.
    #[must_use]
    pub fn new(query_id: &str, queried: Option<&str>, account: Option<&str>) -> Self {
        let account = account.map(|jid| bare_jid(jid).to_string());
        let archive = queried
            .map(|jid| bare_jid(jid).to_string())
            .or_else(|| account.clone());
        Self {
            query_id: query_id.to_string(),
            archive,
            account,
            seen_mam_ids: HashSet::new(),
            messages: Vec::new(),
        }
    }

    /// Borrow the query identifier used to correlate MAM result messages.
    #[must_use]
    pub fn query_id(&self) -> &str {
        &self.query_id
    }

    fn is_from_queried_archive(&self, archived: &ArchivedMessage) -> bool {
        let source = archived.archive.as_ref().or(self.account.as_ref());
        matches!((source, &self.archive), (Some(source), Some(archive)) if source == archive)
    }

    /// Keep the result if it belongs to this query, comes from the queried
    /// archive, and its `mam_id` has not been collected yet; ignore it
    /// otherwise.
    pub fn collect(&mut self, archived: ArchivedMessage) {
        if archived.query_id.as_deref() == Some(&self.query_id)
            && self.is_from_queried_archive(&archived)
            && self.seen_mam_ids.insert(archived.mam_id.clone())
        {
            self.messages.push(archived);
        }
    }

    /// Consume the collector and return the accumulated archived messages in receipt order.
    #[must_use]
    pub fn into_messages(self) -> Vec<ArchivedMessage> {
        self.messages
    }
}

/// Subscribe to the event bus, send the IQ, collect MAM result messages until
/// the IQ correlation resolves, then assemble and return a [`MamPage`].
///
/// The collector runs concurrently with `send_iq` via `tokio::select!`: MAM
/// `<message>` result stanzas arrive on the broadcast bus while the IQ's
/// `<fin/>` response resolves the `send_iq` oneshot. Once the oneshot resolves,
/// the `select!` exits the main loop and we drain any residual results still
/// buffered in the receiver — the driver dispatches transport events in order,
/// so by the time `<fin/>` reaches us every prior MAM result is already in our
/// receiver's ring. A ring overflow in either phase invalidates the whole
/// page: the server's `complete` flag cannot attest to local delivery.
#[cfg(all(feature = "native", not(target_arch = "wasm32")))]
async fn run_mam_query(
    handle: &ClientHandle,
    iq: Element,
    query_id: &str,
) -> ClientResult<MamPage> {
    // Subscribe BEFORE sending so we don't miss any result messages.
    let mut rx = handle.events();
    let iq_target = iq.attr("to").map(str::to_string);

    let account = handle
        .snapshot()
        .binding
        .map(|binding| binding.jid.to_bare().to_string());
    let query = async {
        let mut collector =
            MamResultCollector::new(query_id, iq_target.as_deref(), account.as_deref());
        let mut send_iq_fut = Box::pin(handle.send_iq(iq));

        let fin_el = loop {
            tokio::select! {
                // Move to the drain as soon as the final IQ is available,
                // even under sustained unrelated event traffic.
                biased;
                result = &mut send_iq_fut => break result?,
                event = rx.recv() => match event {
                    Ok(ClientEvent::MamResult(archived)) => collector.collect(*archived),
                    Ok(_) => {}
                    Err(broadcast::error::RecvError::Closed) => {
                        return Err(ClientError::Disconnected);
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => return Err(ClientError::MamResultsLost),
                }
            }
        };

        // Drain any MAM results that landed in the buffer between the final
        // `broadcast.send` and `send_iq` winning the select. Sequential
        // driver dispatch guarantees every prior MAM result is buffered
        // before the IQ result resolves the oneshot.
        loop {
            match rx.try_recv() {
                Ok(ClientEvent::MamResult(archived)) => collector.collect(*archived),
                Ok(_) => continue,
                Err(broadcast::error::TryRecvError::Empty)
                | Err(broadcast::error::TryRecvError::Closed) => break,
                Err(broadcast::error::TryRecvError::Lagged(_)) => {
                    return Err(ClientError::MamResultsLost)
                }
            }
        }

        Ok::<_, ClientError>((fin_el, collector.into_messages()))
    };

    let (fin_el, messages) = timeout(Duration::from_secs(30), query)
        .await
        .map_err(|_| ClientError::Disconnected)??;

    // Only results the collector accepted (this query's id, from the queried
    // archive) may teach display names; an unsolicited result is disregarded.
    for archived in &messages {
        handle.display_names().observe_archived(archived);
    }

    let (rsm, is_complete) = parse_fin_from_iq_result(&fin_el);

    Ok(MamPage {
        messages,
        rsm,
        query_id: query_id.to_string(),
        is_complete,
    })
}

/// Extract RSM and completeness from the IQ result element wrapping `<fin/>`.
#[must_use]
pub fn parse_fin_from_iq_result(iq_result: &Element) -> (RsmPageInfo, bool) {
    // The result may be the raw <fin/> (if send_iq returns it directly) or
    // an <iq type='result'> wrapping a <fin/> child.
    let fin = if iq_result.name() == "fin" && iq_result.ns() == MAM_NS {
        Some(iq_result)
    } else {
        iq_result.get_child("fin", MAM_NS)
    };

    match fin.and_then(parse_mam_fin) {
        Some((rsm, complete)) => (rsm, complete),
        None => (RsmPageInfo::default(), false),
    }
}

// ── Public parse helpers ─────────────────────────────────────────────────────

/// Parse a MAM result `<message>` wrapper into an [`ArchivedMessage`].
///
/// Returns `None` if the element is not a MAM result message.
#[must_use]
pub fn parse_mam_result(element: &Element) -> Option<ArchivedMessage> {
    if element.name() != "message" || element.attr("type") == Some("error") {
        return None;
    }

    let result = element.get_child("result", MAM_NS)?;

    let mam_id = result.attr("id")?.to_string();
    let query_id = result.attr("queryid").map(str::to_string);
    let archive = element.attr("from").map(|from| bare_jid(from).to_string());

    let forwarded = result.get_child("forwarded", FORWARD_NS)?;

    let delay = forwarded.get_child("delay", DELAY_NS);
    let timestamp = delay
        .and_then(|d| d.attr("stamp"))
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map(|dt| dt.with_timezone(&Utc));

    let inner = forwarded
        .children()
        .find(|c| c.name() == "message")?
        .clone();

    // Archived errors are historical protocol outcomes, not incoming content
    // or authority to change a live outbound send.
    if inner.attr("type") == Some("error") {
        return None;
    }

    let from = inner.attr("from").map(str::to_string);
    let to = inner.attr("to").map(str::to_string);
    let message_type = inner.attr("type").unwrap_or("normal").to_string();
    let id = inner.attr("id").and_then(ArchivedMessageId::try_new);

    let body = inner
        .get_child("body", CLIENT_NS)
        .or_else(|| inner.get_child("body", ""))
        .map(|b| b.text());

    // XEP-0201: parse via the canonical `crate::xep::thread::parse_thread`
    // helper so the optional `parent` attribute is surfaced as a typed
    // field instead of being recoverable only via re-parsing `inner`
    // downstream of FFI.
    let thread_ref = crate::xep::thread::parse_thread(&inner);
    let thread = thread_ref.as_ref().map(|t| t.id.clone());
    let parent_thread_id = thread_ref.as_ref().and_then(|t| t.parent.clone());

    // XEP-0359 stanza-id embedded in the inner message.
    let stanza_ids: Vec<StableStanzaId> = inner
        .children()
        .filter(|child| child.name() == "stanza-id" && child.ns() == XEP0359_NS)
        .filter_map(parse_archived_stanza_id)
        .collect();
    let stanza_id = stanza_ids.first().cloned();
    let origin_id = inner
        .get_child("origin-id", XEP0359_NS)
        .and_then(|s| s.attr("id"))
        .filter(|id| !id.is_empty())
        .map(OriginId::new);
    let author_real_jid = parse_archived_author_real_jid(&inner);

    let payload = parse_archived_payload(&inner);

    Some(ArchivedMessage {
        mam_id,
        query_id,
        archive,
        id,
        stanza_id,
        origin_id,
        timestamp,
        from,
        to,
        message_type,
        body,
        thread,
        stanza_ids,
        parent_thread_id,
        author_real_jid,
        inner,
        payload,
    })
}

fn parse_archived_payload(inner: &Element) -> ArchivedPayload {
    let message = match crate::messaging::parse(inner) {
        Some(crate::messaging::MessagingEvent::Message(message)) => Some(message),
        _ => None,
    };
    let call = crate::messaging::parse_call_event(inner).map(Box::new);
    ArchivedPayload { message, call }
}

fn parse_archived_stanza_id(element: &Element) -> Option<StableStanzaId> {
    let id = element.attr("id").filter(|id| !id.is_empty())?;
    let by = element
        .attr("by")
        .filter(|by| !by.is_empty())?
        .parse::<jid::Jid>()
        .ok()?;
    Some(StableStanzaId::new(id, by))
}

/// Parse a MAM `<fin/>` element into [`RsmPageInfo`] and a completeness flag.
///
/// Returns `None` if the element is not a MAM `<fin/>`.
#[must_use]
pub fn parse_mam_fin(element: &Element) -> Option<(RsmPageInfo, bool)> {
    if element.name() != "fin" || element.ns() != MAM_NS {
        return None;
    }

    let is_complete = element.attr("complete") == Some("true");

    let set = element.get_child("set", RSM_NS);

    let first = set
        .and_then(|s| s.get_child("first", RSM_NS))
        .map(|e| e.text());

    let last = set
        .and_then(|s| s.get_child("last", RSM_NS))
        .map(|e| e.text());

    let count = set
        .and_then(|s| s.get_child("count", RSM_NS))
        .and_then(|e| e.text().parse::<u32>().ok());

    let index = set
        .and_then(|s| s.get_child("first", RSM_NS))
        .and_then(|e| e.attr("index"))
        .and_then(|v| v.parse::<u32>().ok());

    Some((
        RsmPageInfo {
            first,
            last,
            count,
            index,
            is_complete,
        },
        is_complete,
    ))
}

// ── Tests ────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests;
