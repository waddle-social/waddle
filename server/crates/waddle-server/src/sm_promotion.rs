//! Facade re-exporting SM-expiry promotion from `waddle-sm` and retaining
//! tests coupled to `WebSocketState` and `IngressFixture`.

pub use waddle_sm::sm_promotion::{
    confirm_pending_promotion, custody_completion, is_remote_sender,
    is_senderless_inbox_projection, parse_stanza, promote_displaced_sessions,
    promote_guarded_sessions, promote_ingress_custody, promote_session_unacked,
    promote_session_with_custody, promote_terminal_overflow_entry, prune_promoted_sequences,
    prune_promoted_then_reinsert_for_retry, recent_tombstones_for_promotion,
    reinsert_failed_session_for_retry, release_row_backed_replay_copies,
    scrub_pending_for_tombstones_recorded_during_promotion, DisplacedPromotionDeps,
    DisplacedPromotionOutcome, PromotedOutcome, PromotionBatchGuard, PromotionFailureReason,
    PromotionScrubOutcome, PromotionSessionGuard, PromotionSummary, RowBackedReleaseOutcome,
    TerminalOverflowPromotionDeps,
};

#[cfg(test)]
mod server_tests;
