//! Message Archive Management (MAM) implementation.
//!
//! Implements XEP-0313 for message history storage and retrieval.
//!
//! ## Storage
//!
//! The [`storage`] module provides persistent storage backends for archived
//! messages. The primary implementation is [`TenantMamStorage`], on a per-tenant
//! Turso database.
//!
//! ## IQ Handling
//!
//! Shared query/result models and reusable XML parsing/building helpers live in
//! `waddle-xmpp-core` so server and client crates can share typed history
//! primitives without runtime coupling.

pub mod projection;
pub mod storage;

pub use storage::executor_ops;
pub use storage::{
    lock_archive_sequence, lock_archive_sequence_sync, query_archive, store_archived_message,
    store_archived_message_sync, ArchiveExpectation, InMemoryMamStorage, MamArchiveKind, MamRow,
    MamSql, MamSqlError, MamSqlExecutor, MamSqlSyncExecutor, MamStorage, MamStorageError,
    MamTxStoreError, MamTxStoreOutcome, MamValue, StoreOutcome, TenantMamStorage,
    TerminalTombstoneOutcome,
};
pub use waddle_xmpp_core::mam::{
    archived_inner_message, build_fin_iq, build_metadata_iq, build_query_form_iq,
    build_result_messages, correction_payload_like_pattern, is_mam_metadata_query, is_mam_query,
    is_mam_query_form_request, parse_mam_query, ArchiveBounds, ArchiveEdge, ArchiveOrdinal,
    ArchiveOrdinalError, ArchivedMention, ArchivedMessage, ArchivedModeration, ArchivedReactionSet,
    ArchivedReference, ArchivedReply, ArchivedRetraction, ArchivedRichMessage, ArchivedRichPayload,
    ArchivedTombstone, CorrectionScope, MamQuery, MamResult, RichMessageId, RichText, ThreadId,
    FULLTEXT_MAM_FIELD, FULLTEXT_MAM_NS, MAM_NS, RSM_NS, STANZA_ID_NS,
};
