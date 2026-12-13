//! Native Discussions uses the same threads IQ and opaque RSM cursors as web.
use jid::BareJid;
use minidom::Element;
use uuid::Uuid;

use waddle_xmpp_client::xep::threads::{
    build_fetch_threads_iq, parse_threads_response, FetchThreadsQuery, ThreadEntry, ThreadSort,
    ThreadStatusFilter,
};

use crate::error::client_error_to_waddle;
use crate::messaging_verbs::send_iq_with_timeout;
use crate::{WaddleClient, WaddleError};

#[derive(uniffi::Enum, Clone, Copy, Debug)]
pub enum WaddleThreadStatusFilter {
    All,
    Unread,
    Following,
}

#[derive(uniffi::Enum, Clone, Copy, Debug)]
pub enum WaddleThreadSort {
    Recent,
    Unread,
    Replies,
}

#[derive(uniffi::Record, Clone, Debug)]
pub struct WaddleThreadsPage {
    pub total: u64,
    pub unread_threads: u64,
    pub next_cursor: Option<String>,
    pub entries: Vec<WaddleThreadEntry>,
}

#[derive(uniffi::Record, Clone, Debug)]
pub struct WaddleThreadEntry {
    pub channel: String,
    pub thread_id: String,
    pub last_stanza_id: String,
    pub last_activity: String,
    pub unread: u32,
    pub reply_count: u32,
    pub has_unread: bool,
    pub root_author: Option<String>,
    pub preview: Option<String>,
    pub thread_title: Option<String>,
    pub call_thread: Option<WaddleThreadCallAnchor>,
    pub call_thread_ended: Option<WaddleThreadCallEnded>,
}

#[derive(uniffi::Record, Clone, Debug)]
pub struct WaddleThreadCallAnchor {
    pub kind: String,
    pub media: Vec<String>,
}

#[derive(uniffi::Record, Clone, Debug)]
pub struct WaddleThreadCallEnded {
    pub ended: String,
    pub duration: String,
}

impl From<ThreadEntry> for WaddleThreadEntry {
    fn from(entry: ThreadEntry) -> Self {
        Self {
            channel: entry.channel,
            thread_id: entry.thread_id,
            last_stanza_id: entry.last_stanza_id,
            last_activity: entry.last_activity,
            unread: entry.unread,
            reply_count: entry.reply_count,
            has_unread: entry.has_unread,
            root_author: entry.root_author,
            preview: entry.preview,
            thread_title: entry.thread_title,
            call_thread: entry.call_thread.map(|call| WaddleThreadCallAnchor {
                kind: call.kind.as_token().to_owned(),
                media: call.media.token_list(),
            }),
            call_thread_ended: entry.call_thread_ended.map(|call| WaddleThreadCallEnded {
                ended: call.ended,
                duration: call.duration,
            }),
        }
    }
}

#[uniffi::export(async_runtime = "tokio")]
impl WaddleClient {
    /// Fetch one page of discussions, optionally scoped to a single room or peer.
    pub async fn fetch_threads(
        &self,
        status: WaddleThreadStatusFilter,
        sort: WaddleThreadSort,
        search: Option<String>,
        channel: Option<String>,
        page_size: u32,
        after_cursor: Option<String>,
    ) -> Result<WaddleThreadsPage, WaddleError> {
        let channel = channel
            .map(|jid| jid.parse::<BareJid>())
            .transpose()
            .map_err(|_| WaddleError::InvalidJid)?;
        let handle = self.clone_handle().await.ok_or(WaddleError::NotConnected)?;
        let query = FetchThreadsQuery {
            status: match status {
                WaddleThreadStatusFilter::All => ThreadStatusFilter::All,
                WaddleThreadStatusFilter::Unread => ThreadStatusFilter::Unread,
                WaddleThreadStatusFilter::Following => ThreadStatusFilter::Following,
            },
            sort: match sort {
                WaddleThreadSort::Recent => ThreadSort::Recent,
                WaddleThreadSort::Unread => ThreadSort::Unread,
                WaddleThreadSort::Replies => ThreadSort::Replies,
            },
            channel,
            search: search.as_deref(),
            page_size: Some(page_size),
            after_cursor: after_cursor.as_deref(),
            active_since: None,
        };
        let iq = build_fetch_threads_iq(&Uuid::new_v4().to_string(), &query);
        let response = send_iq_with_timeout(&handle, iq)
            .await
            .map_err(|error| client_error_to_waddle(&error))?;
        WaddleThreadsPage::try_from(&response)
    }
}

impl TryFrom<&Element> for WaddleThreadsPage {
    type Error = WaddleError;

    fn try_from(response: &Element) -> Result<Self, Self::Error> {
        let page = parse_threads_response(response).ok_or(WaddleError::MalformedResponse)?;
        Ok(Self {
            total: page.total,
            unread_threads: page.unread_threads,
            next_cursor: page.next_cursor,
            entries: page.entries.into_iter().map(Into::into).collect(),
        })
    }
}
