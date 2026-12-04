//! Startup backfill for the OIDC → PEP profile bridge.
//!
//! Iterates users with sync-relevant claim state (a non-null
//! `users.avatar_url` or `users.display_name`) and dispatches
//! [`ensure_pep_profile_published`] with bounded concurrency. The
//! publish helper is idempotent at the wire level (PR3 keys avatar
//! data on SHA-1; PR4's removal flow checks the metadata-present
//! probe), so a "best effort" boot-time pass is safe to repeat.
//!
//! Per-user throttle: when a previous attempt's
//! [`FetchError::kind`] indicated a permanent failure (`4xx`,
//! `mime_rejected`, `size_exceeded`, `ssrf_blocked`,
//! `magic_byte_mismatch`, or `invalid_url`) the backfill skips the
//! user for [`PERMANENT_FAILURE_COOLDOWN`] before retrying. State
//! lives in `user_avatar_fetch_state`, keyed on the account's bare JID (`user_jid`).
//!
//! Concurrency is serialized per-(BareJid) by
//! [`ensure_pep_profile_published`]'s internal lock — concurrent
//! client vCard writes for the same user during a backfill pass do
//! not interleave with the chain's read-modify-write.

use crate::db::Value;
use chrono::{DateTime, Duration, Utc};
use futures::stream::{self, StreamExt};
use jid::BareJid;
use kameo::actor::ActorRef;
use thiserror::Error;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};
use url::Url;
use waddle_tenancy::reentrancy_scope;

use super::fetch::fetch_policy_digest;
use super::publish::{ensure_pep_profile_published, ProfilePublishDeps};
use super::source::{NameIntent, PhotoIntent, ProfileSource, ProfileSyncError};
use crate::db::actor::{DbActor, DbExecute, DbQuery};

/// Concurrency cap on outbound avatar fetches during backfill.
/// Avoids hammering the IDP / a slow CDN at boot.
const MAX_INFLIGHT: usize = 4;

/// Cool-down after a permanent failure before the backfill retries
/// the same user. Matches the RFC 363 "skip re-attempt for 24h
/// after a 4xx" rule.
const PERMANENT_FAILURE_COOLDOWN: Duration = Duration::hours(24);

/// Error kinds (from `FetchError::kind()` plus a synthesized
/// `invalid_url` for parse-failure rows) that count as permanent
/// for the throttle. Anything not on this list is treated as
/// transient — re-attempted every boot until it succeeds or
/// flips to a permanent kind.
const PERMANENT_KINDS: &[&str] = &[
    "permanent_4xx",
    "mime_rejected",
    "size_exceeded",
    "ssrf_blocked",
    "magic_byte_mismatch",
    "transcode_failed",
    "invalid_url",
    "invalid_scheme",
    "missing_host",
];

/// Subset of `PERMANENT_KINDS` whose verdict can flip when the
/// build's fetch policy widens (allowlist additions, cap relaxations,
/// new decoder logic). When the persisted
/// `last_fetch_policy_digest` does not match the current build's
/// digest, rows whose `last_error` is in this set are treated as
/// not-yet-attempted so the backfill retries them on the next boot
/// — closing the "deploy widened the policy but throttle still
/// suppresses the affected users" gap (#451).
///
/// Each entry must correspond to an input that's actually folded
/// into [`fetch_policy_digest`]; otherwise the kind would only get
/// retried piggybacking on unrelated digest changes, which is
/// incoherent. Today the digest covers the size cap, the dimension
/// cap, and the MIME allowlist, so:
/// - `mime_rejected`, `magic_byte_mismatch`, `transcode_failed` →
///   verdict is gated by `AllowedMime::ALL` and the decoder logic
///   it dispatches.
/// - `size_exceeded` → verdict is gated by `MAX_BYTES`.
///
/// Excluded kinds are either upstream-bound (the IDP serves a 404,
/// the URL is malformed, the host is missing, the scheme is wrong)
/// or gated by inputs the digest doesn't track. `ssrf_blocked` is
/// in the latter bucket — the SSRF predicate (`is_global_ipv4/6`
/// and the per-call `FetchPolicy` SSRF knobs) isn't hashed into
/// the digest, so listing the kind here would only invalidate
/// piggybacking on unrelated MIME/cap changes. If a future PR
/// folds an SSRF-policy marker into the digest, add the kind here
/// in the same change.
const POLICY_DEPENDENT_KINDS: &[&str] = &[
    "mime_rejected",
    "magic_byte_mismatch",
    "transcode_failed",
    "size_exceeded",
];

/// Aggregate counts of a backfill run.
#[derive(Debug, Default, Clone)]
pub struct BackfillReport {
    pub total: usize,
    pub processed: usize,
    pub skipped_throttled: usize,
    pub failed: usize,
}

/// Typed error from the backfill helpers — the storage seam can't
/// be statically typed past the kameo `ask` boundary, but the rest
/// of the chain returns typed `ProfileSyncError`. Wrapping the
/// stringly-typed actor errors here keeps the boundary explicit.
#[derive(Debug, Error)]
pub enum BackfillError {
    #[error("backfill storage failure: {0}")]
    Storage(String),
    #[error(transparent)]
    Sync(#[from] ProfileSyncError),
}

/// One row of backfill input — the OIDC claim state plus the
/// throttle adjuncts.
#[derive(Debug, Clone)]
struct BackfillRow {
    /// The account's stored bare JID. Accounts of different tenants may
    /// share a localpart, so the JID, not the localpart, names the account
    /// whose profile is published and whose throttle state is kept.
    jid: String,
    avatar_url: Option<String>,
    display_name: Option<String>,
    last_attempt_at: Option<String>,
    last_error: Option<String>,
    /// Policy digest in effect when the previous attempt was
    /// recorded. `None` indicates the row predates the digest column
    /// (V0004 migration just landed) — treated as "stale build" so
    /// policy-dependent throttles get retried, identical to the
    /// digest-mismatch case.
    last_fetch_policy_digest: Option<String>,
}

/// Run a one-shot backfill. Each account is published under the bare JID
/// stored in its `users` row, so an account of any tenant is published at its
/// own domain. `cancel` is checked between rows so SIGTERM
/// short-circuits the run instead of letting an N-row pass block
/// the graceful-shutdown drain past the deployment grace period.
///
/// Returns aggregate counters useful for boot-time telemetry.
/// Per-user failures are logged and persisted but never abort the
/// run; cancellation does abort (with the partial counts up to that
/// point reflected in the report's `processed`/`failed` fields).
pub async fn run_startup_backfill(
    deps: &ProfilePublishDeps,
    cancel: CancellationToken,
) -> BackfillReport {
    // Each served tenant's accounts are in its own database.
    let mut rows = Vec::new();
    for db in crate::server::tenant_sweeps::served_dbs(&deps.state) {
        match load_users(db.global_actor()).await {
            Ok(loaded) => rows.extend(loaded),
            Err(error) => {
                warn!(error = %error, "Profile backfill aborted at user load");
                return BackfillReport::default();
            }
        }
    }
    let mut report = BackfillReport {
        total: rows.len(),
        ..BackfillReport::default()
    };
    if rows.is_empty() {
        debug!("Profile backfill: no rows to process");
        return report;
    }
    info!(total = rows.len(), "Profile backfill: starting");

    let now = Utc::now();
    let cancel_for_workers = cancel.clone();
    // `buffer_unordered` polls every in-flight row from this one task, but
    // `TenantDb` names a write transaction's holder by task: without an
    // identity of its own, a row that opens its pubsub write transaction makes
    // every sibling row's write fail as re-entrant instead of queueing. Each
    // row therefore runs in its own re-entrancy scope.
    let outcomes = stream::iter(rows)
        .map(|row| {
            let cancel = cancel_for_workers.clone();
            reentrancy_scope(async move {
                if cancel.is_cancelled() {
                    return ProcessOutcome::Cancelled;
                }
                process_row(deps, row, now).await
            })
        })
        .buffer_unordered(MAX_INFLIGHT)
        .collect::<Vec<_>>()
        .await;

    let mut cancelled_count = 0usize;
    for outcome in outcomes {
        match outcome {
            ProcessOutcome::Ran => report.processed += 1,
            ProcessOutcome::ThrottledSkip => report.skipped_throttled += 1,
            ProcessOutcome::Failed => report.failed += 1,
            ProcessOutcome::Cancelled => cancelled_count += 1,
        }
    }

    if cancelled_count > 0 {
        info!(
            cancelled = cancelled_count,
            total = report.total,
            processed = report.processed,
            "Profile backfill: cancelled mid-pass (graceful shutdown)"
        );
    } else {
        info!(
            total = report.total,
            processed = report.processed,
            skipped_throttled = report.skipped_throttled,
            failed = report.failed,
            "Profile backfill: complete"
        );
    }
    report
}

/// What `process_row` decided to do for a single user.
#[derive(Debug, Clone, Copy)]
enum ProcessOutcome {
    /// The publish chain ran (success or no-op).
    Ran,
    /// Skipped because of the permanent-failure cool-down.
    ThrottledSkip,
    /// The publish chain returned an error.
    Failed,
    /// The cancellation token fired before this row started.
    Cancelled,
}

async fn process_row(
    deps: &ProfilePublishDeps,
    row: BackfillRow,
    now: DateTime<Utc>,
) -> ProcessOutcome {
    if should_throttle(&row, now, fetch_policy_digest()) {
        debug!(
            jid = %row.jid,
            last_error = ?row.last_error,
            "Profile backfill: throttled (permanent-failure cool-down)"
        );
        return ProcessOutcome::ThrottledSkip;
    }

    let bare = match row.jid.parse::<BareJid>() {
        Ok(bare) => bare,
        Err(error) => {
            warn!(
                error = %error,
                jid = %row.jid,
                "Profile backfill: skipping user with invalid JID"
            );
            return ProcessOutcome::Failed;
        }
    };

    let db = crate::server::tenant_sweeps::db_of(&deps.state, &bare);
    let db_actor = db.global_actor();

    // Track whether the malformed-URL persist needs to fire later —
    // we don't want to abort the whole row just because the PHOTO
    // axis is unhealthy. A user with a bad `avatar_url` claim but a
    // valid `display_name` should still get their FN backfilled.
    let mut photo_url_was_invalid = false;

    let photo = match row.avatar_url.as_deref() {
        Some(s) => match Url::parse(s) {
            Ok(url) => PhotoIntent::SetFromUrl(url),
            Err(error) => {
                warn!(
                    error = %error,
                    jid = %bare,
                    raw_url = %s,
                    "Profile backfill: malformed avatar_url; skipping PHOTO axis and continuing with NAME"
                );
                photo_url_was_invalid = true;
                PhotoIntent::Skip
            }
        },
        // No avatar claim: remove any picture (an idempotent no-op
        // via the metadata-present probe when there is none).
        None => PhotoIntent::Remove,
    };

    // Match the OIDC callback's three-way semantics:
    //   - Some non-empty → `NameIntent::Set` (replace/insert).
    //   - Some empty/whitespace → `NameIntent::Remove` (a blank
    //     `display_name` claim means "no name" — clear stale FN).
    //   - None → `NameIntent::Remove` (claim absent — clear).
    // Without this alignment, a user whose IDP cleared their `name`
    // claim AFTER an earlier sync would leave the stale FN on the
    // PEP/vcard surface across boots until they next log in.
    let name = match row.display_name.as_deref().map(str::trim) {
        Some(s) if !s.is_empty() => NameIntent::Set(s.to_string()),
        _ => NameIntent::Remove,
    };

    if matches!(photo, PhotoIntent::Skip) && matches!(name, NameIntent::Skip) {
        // Nothing to do for this user via the publish chain.
        // Persist the invalid_url state if that's why PHOTO was
        // skipped, so the throttle prevents re-attempting the bad
        // URL every boot.
        if photo_url_was_invalid {
            if let Err(error) = persist_attempt(db_actor, &row.jid, now, Some("invalid_url")).await
            {
                warn!(
                    error = %error,
                    jid = %bare,
                    "Profile backfill: failed to persist invalid_url state"
                );
            }
            return ProcessOutcome::Failed;
        }
        return ProcessOutcome::Ran;
    }

    let source = ProfileSource::Oidc { photo, name };
    match ensure_pep_profile_published(deps, &bare, source).await {
        Ok(_) => {
            // Honor the "invalid_url" persistent throttle even when
            // the FN axis succeeds — re-fetching the same bad URL
            // every boot is the failure mode the throttle exists to
            // prevent.
            let kind = if photo_url_was_invalid {
                Some("invalid_url")
            } else {
                None
            };
            if let Err(error) = persist_attempt(db_actor, &row.jid, now, kind).await {
                warn!(
                    error = %error,
                    jid = %bare,
                    "Profile backfill: failed to persist success state (continuing)"
                );
            }
            if photo_url_was_invalid {
                // Half-fail: FN may have run but the PHOTO URL was
                // bad. Surface as Failed so the operator counter
                // reflects that something needs human attention.
                ProcessOutcome::Failed
            } else {
                ProcessOutcome::Ran
            }
        }
        Err(error) => {
            let kind = match &error {
                ProfileSyncError::Fetch(fetch_error) => fetch_error.kind(),
                _ => "publish_failed",
            };
            warn!(
                error = %error,
                jid = %bare,
                kind,
                "Profile backfill: per-user failure (continuing)"
            );
            if let Err(persist_err) = persist_attempt(db_actor, &row.jid, now, Some(kind)).await {
                warn!(
                    error = %persist_err,
                    jid = %bare,
                    "Profile backfill: failed to persist failure state"
                );
            }
            ProcessOutcome::Failed
        }
    }
}

/// Pure throttle decision — exposed at module scope so a unit test
/// can exercise it without touching the database.
///
/// Semantics:
/// - No `last_attempt_at` row → not throttled.
/// - Last error is in `POLICY_DEPENDENT_KINDS` AND the persisted
///   policy digest does not match the current build's digest →
///   not throttled (the deploy widened the policy; retry now
///   instead of waiting out the 24h cool-down). This is the #451
///   behaviour: a fresh deploy auto-clears stale policy-dependent
///   throttles. `None`-digest rows pre-date V0004 and are
///   conservatively treated as mismatch.
/// - `last_attempt_at` parses, last error is a permanent kind, and
///   `now - last_attempt <= PERMANENT_FAILURE_COOLDOWN` → throttled.
/// - `last_attempt_at` parses, last error is transient OR `None` →
///   not throttled (transient errors retry every boot; success
///   never throttles).
/// - `last_attempt_at` FAILS to parse AND last error is a permanent
///   kind → **throttled** (fail-closed). A corrupted timestamp is
///   indistinguishable from a recent permanent failure to the
///   throttle, so we err on the side of not re-hammering the IDP
///   until a human resets the row. Transient kinds with a corrupt
///   timestamp still proceed (re-attempt is the safe default).
/// - Negative `now - last_attempt` (clock skew backward) is treated
///   as "within the cool-down" — falls through to the kind check.
fn should_throttle(row: &BackfillRow, now: DateTime<Utc>, current_digest: &str) -> bool {
    let last_error_kind = row.last_error.as_deref();
    let last_error_is_permanent = matches!(
        last_error_kind,
        Some(kind) if PERMANENT_KINDS.contains(&kind)
    );
    // Policy-dependent kinds with a stale digest auto-invalidate so
    // a deploy that widens the fetch policy retries the affected
    // users on the next backfill round (#451). Checked before the
    // timestamp parse so a corrupted timestamp can't keep a
    // policy-stale row throttled forever.
    let policy_dependent_and_stale = matches!(
        last_error_kind,
        Some(kind)
            if POLICY_DEPENDENT_KINDS.contains(&kind)
                && row.last_fetch_policy_digest.as_deref() != Some(current_digest)
    );
    if policy_dependent_and_stale {
        return false;
    }
    let Some(parsed) = row
        .last_attempt_at
        .as_deref()
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map(|d| d.with_timezone(&Utc))
    else {
        // No row OR unparseable timestamp.
        if row.last_attempt_at.is_some() && last_error_is_permanent {
            // Corrupted permanent-failure row → fail-closed.
            return true;
        }
        return false;
    };
    let elapsed = now.signed_duration_since(parsed);
    if elapsed > PERMANENT_FAILURE_COOLDOWN {
        return false;
    }
    last_error_is_permanent
}

async fn load_users(db_actor: &ActorRef<DbActor>) -> Result<Vec<BackfillRow>, BackfillError> {
    let rows = db_actor
        .ask(DbQuery {
            sql: r#"
                SELECT u.jid, u.avatar_url, u.display_name,
                       s.last_attempt_at, s.last_error, s.last_fetch_policy_digest
                FROM users u
                LEFT JOIN user_avatar_fetch_state s
                  ON s.user_jid = u.jid
                WHERE u.avatar_url IS NOT NULL OR u.display_name IS NOT NULL
            "#
            .to_string(),
            params: vec![],
        })
        .await
        .map_err(|e| BackfillError::Storage(e.to_string()))?;

    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let jid = match row.first() {
            Some(crate::db::Value::Text(s)) => s.clone(),
            _ => continue,
        };
        let text_at = |idx: usize| {
            row.get(idx).and_then(|v| match v {
                crate::db::Value::Text(s) => Some(s.clone()),
                _ => None,
            })
        };
        out.push(BackfillRow {
            jid,
            avatar_url: text_at(1),
            display_name: text_at(2),
            last_attempt_at: text_at(3),
            last_error: text_at(4),
            last_fetch_policy_digest: text_at(5),
        });
    }
    Ok(out)
}

async fn persist_attempt(
    db_actor: &ActorRef<DbActor>,
    user_jid: &str,
    now: DateTime<Utc>,
    error_kind: Option<&str>,
) -> Result<(), BackfillError> {
    let now_str = now.to_rfc3339();
    let error_value: Value = error_kind.into();
    let digest = fetch_policy_digest().to_string();
    db_actor
        .ask(DbExecute {
            sql: r#"
                INSERT INTO user_avatar_fetch_state
                  (user_jid, last_attempt_at, last_error,
                   last_fetch_policy_digest, updated_at)
                VALUES (?, ?, ?, ?, ?)
                ON CONFLICT(user_jid) DO UPDATE
                  SET last_attempt_at = excluded.last_attempt_at,
                      last_error = excluded.last_error,
                      last_fetch_policy_digest = excluded.last_fetch_policy_digest,
                      updated_at = excluded.updated_at
            "#
            .to_string(),
            params: vec![
                user_jid.into(),
                now_str.clone().into(),
                error_value,
                digest.into(),
                now_str.into(),
            ],
        })
        .await
        .map_err(|e| BackfillError::Storage(e.to_string()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Stable digest used by the `should_throttle` tests below. The
    /// test fixture sets `row.last_fetch_policy_digest` to this same
    /// value so the digest-mismatch branch is bypassed and the rest
    /// of the throttle semantics get tested in isolation. Tests that
    /// specifically exercise the policy-stale path override the
    /// digest explicitly.
    const TEST_DIGEST: &str = "test_digest_v1";

    fn row_with(last_attempt: Option<&str>, last_error: Option<&str>) -> BackfillRow {
        BackfillRow {
            jid: "alice@waddle.social".into(),
            avatar_url: Some("https://example.com/a.png".into()),
            display_name: None,
            last_attempt_at: last_attempt.map(str::to_string),
            last_error: last_error.map(str::to_string),
            last_fetch_policy_digest: Some(TEST_DIGEST.to_string()),
        }
    }

    #[test]
    fn should_throttle_returns_false_when_no_prior_attempt() {
        let now = Utc::now();
        assert!(!should_throttle(&row_with(None, None), now, TEST_DIGEST));
        assert!(!should_throttle(
            &row_with(None, Some("permanent_4xx")),
            now,
            TEST_DIGEST
        ));
    }

    #[test]
    fn should_throttle_returns_false_after_cooldown() {
        let now = Utc::now();
        let twenty_five_hours_ago = (now - Duration::hours(25)).to_rfc3339();
        assert!(!should_throttle(
            &row_with(Some(&twenty_five_hours_ago), Some("permanent_4xx")),
            now,
            TEST_DIGEST
        ));
    }

    #[test]
    fn should_throttle_returns_true_for_recent_permanent_failures() {
        let now = Utc::now();
        let one_hour_ago = (now - Duration::hours(1)).to_rfc3339();
        for kind in [
            "permanent_4xx",
            "mime_rejected",
            "size_exceeded",
            "ssrf_blocked",
            "magic_byte_mismatch",
            "invalid_url",
        ] {
            assert!(
                should_throttle(&row_with(Some(&one_hour_ago), Some(kind)), now, TEST_DIGEST),
                "kind {kind} must throttle"
            );
        }
    }

    #[test]
    fn should_throttle_returns_false_for_recent_transient_failures() {
        let now = Utc::now();
        let one_hour_ago = (now - Duration::hours(1)).to_rfc3339();
        for kind in ["network", "transient_5xx", "dns", "publish_failed"] {
            assert!(
                !should_throttle(&row_with(Some(&one_hour_ago), Some(kind)), now, TEST_DIGEST),
                "kind {kind} must NOT throttle (transient)"
            );
        }
    }

    #[test]
    fn should_throttle_returns_false_when_recent_success() {
        let now = Utc::now();
        let one_hour_ago = (now - Duration::hours(1)).to_rfc3339();
        assert!(!should_throttle(
            &row_with(Some(&one_hour_ago), None),
            now,
            TEST_DIGEST
        ));
    }

    #[test]
    fn should_throttle_at_exact_cooldown_boundary() {
        // Exactly 24h ago — cool-down comparison is `>` not `>=`,
        // so this still throttles. Verify the boundary so future
        // refactors don't silently flip the semantics.
        let now = Utc::now();
        let exactly_24h_ago = (now - Duration::hours(24)).to_rfc3339();
        assert!(should_throttle(
            &row_with(Some(&exactly_24h_ago), Some("permanent_4xx")),
            now,
            TEST_DIGEST
        ));
    }

    #[test]
    fn should_throttle_for_clock_skew_backward() {
        // last_attempt > now (negative elapsed). Treat as "within the
        // cool-down" → throttle if kind is permanent.
        let now = Utc::now();
        let an_hour_in_the_future = (now + Duration::hours(1)).to_rfc3339();
        assert!(should_throttle(
            &row_with(Some(&an_hour_in_the_future), Some("permanent_4xx")),
            now,
            TEST_DIGEST
        ));
        assert!(!should_throttle(
            &row_with(Some(&an_hour_in_the_future), Some("network")),
            now,
            TEST_DIGEST
        ));
    }

    #[test]
    fn should_throttle_fail_closed_on_unparseable_permanent() {
        // Corrupted timestamp + permanent kind → fail-closed.
        let now = Utc::now();
        assert!(should_throttle(
            &row_with(Some("not-an-rfc3339-timestamp"), Some("permanent_4xx")),
            now,
            TEST_DIGEST
        ));
    }

    #[test]
    fn should_throttle_fail_open_on_unparseable_transient() {
        // Corrupted timestamp + transient kind → fail-open (retry).
        let now = Utc::now();
        assert!(!should_throttle(
            &row_with(Some("garbage"), Some("network")),
            now,
            TEST_DIGEST
        ));
    }

    #[test]
    fn should_throttle_holds_throttle_for_policy_dependent_kinds_when_digest_matches() {
        // Negative twin of the digest-mismatch test below: when the
        // persisted digest matches the current build, the 24h
        // cool-down still suppresses re-attempts within the window.
        // Without this contract, a regression that always returned
        // `false` from the digest comparison would silently turn the
        // throttle into a no-op for every policy-dependent kind.
        let now = Utc::now();
        let one_hour_ago = (now - Duration::hours(1)).to_rfc3339();
        for kind in POLICY_DEPENDENT_KINDS {
            // `row_with` already sets `last_fetch_policy_digest =
            // Some(TEST_DIGEST)` so the digest matches by default.
            let row = row_with(Some(&one_hour_ago), Some(kind));
            assert!(
                should_throttle(&row, now, TEST_DIGEST),
                "kind {kind} with matching digest MUST still throttle within the 24h window"
            );
        }
    }

    #[test]
    fn should_throttle_invalidates_policy_dependent_kinds_on_digest_mismatch() {
        // Core #451 behaviour: a row that previously failed for a
        // policy-dependent reason gets retried after a fetch-policy
        // change (digest mismatch), even within the 24h cool-down.
        let now = Utc::now();
        let one_hour_ago = (now - Duration::hours(1)).to_rfc3339();
        for kind in POLICY_DEPENDENT_KINDS {
            let row = BackfillRow {
                last_fetch_policy_digest: Some("old_digest_v0".to_string()),
                ..row_with(Some(&one_hour_ago), Some(kind))
            };
            assert!(
                !should_throttle(&row, now, TEST_DIGEST),
                "kind {kind} with stale digest MUST NOT throttle (#451)"
            );
        }
    }

    #[test]
    fn should_throttle_invalidates_policy_dependent_kinds_when_digest_is_null() {
        // Rows persisted before V0004 have `last_fetch_policy_digest
        // = NULL`. Treat that the same as a stale digest so the
        // first backfill after the migration retries the affected
        // users without manual SQL.
        let now = Utc::now();
        let one_hour_ago = (now - Duration::hours(1)).to_rfc3339();
        for kind in POLICY_DEPENDENT_KINDS {
            let row = BackfillRow {
                last_fetch_policy_digest: None,
                ..row_with(Some(&one_hour_ago), Some(kind))
            };
            assert!(
                !should_throttle(&row, now, TEST_DIGEST),
                "kind {kind} with NULL digest MUST NOT throttle (V0004 migration path)"
            );
        }
    }

    #[test]
    fn should_throttle_keeps_upstream_kinds_throttled_across_digest_changes() {
        // Upstream-bound failures (4xx, malformed URL, missing host,
        // wrong scheme) are not in `POLICY_DEPENDENT_KINDS` and
        // therefore continue to honour the 24h cool-down regardless
        // of digest state. A code deploy doesn't change whether the
        // user's avatar URL still 404s.
        let now = Utc::now();
        let one_hour_ago = (now - Duration::hours(1)).to_rfc3339();
        for kind in [
            "permanent_4xx",
            "invalid_url",
            "invalid_scheme",
            "missing_host",
        ] {
            let row = BackfillRow {
                last_fetch_policy_digest: Some("old_digest_v0".to_string()),
                ..row_with(Some(&one_hour_ago), Some(kind))
            };
            assert!(
                should_throttle(&row, now, TEST_DIGEST),
                "kind {kind} is upstream-bound; digest mismatch MUST NOT lift the cool-down"
            );
        }
    }

    #[test]
    fn should_throttle_invalidates_policy_dependent_with_corrupted_timestamp() {
        // Belt-and-suspenders: the digest-mismatch short-circuit
        // runs before the timestamp parse, so even a corrupted
        // timestamp on a policy-dependent row gets retried after a
        // policy widening. Without this, a row that fail-closed
        // under the old build would stay throttled forever.
        let now = Utc::now();
        let row = BackfillRow {
            last_fetch_policy_digest: Some("old_digest_v0".to_string()),
            ..row_with(Some("not-an-rfc3339-timestamp"), Some("mime_rejected"))
        };
        assert!(!should_throttle(&row, now, TEST_DIGEST));
    }

    #[test]
    fn policy_dependent_kinds_subset_of_permanent_kinds() {
        // Every policy-dependent kind must also be a permanent
        // kind; otherwise the 24h cool-down would never throttle it
        // in the first place and the V0004 invalidation path would
        // be a no-op.
        for kind in POLICY_DEPENDENT_KINDS {
            assert!(
                PERMANENT_KINDS.contains(kind),
                "policy-dependent kind {kind:?} must also be in PERMANENT_KINDS"
            );
        }
    }

    #[test]
    fn permanent_kinds_subset_of_fetch_error_kinds() {
        // Pin the contract: every `PERMANENT_KINDS` entry must
        // either be a real `FetchError::kind()` value OR the
        // synthesized `"invalid_url"` (which the backfill
        // emits itself for `Url::parse` failures). A future rename
        // in `fetch.rs` would silently break the throttle without
        // this guard.
        use super::super::fetch::FetchError;
        use std::net::{IpAddr, Ipv4Addr};
        let representatives: &[(FetchError, &str)] = &[
            (FetchError::InvalidScheme("http".into()), "invalid_scheme"),
            (FetchError::MissingHost, "missing_host"),
            (
                FetchError::SsrfBlocked(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1))),
                "ssrf_blocked",
            ),
            (FetchError::Http(404), "permanent_4xx"),
            (FetchError::MimeRejected(None), "mime_rejected"),
            (FetchError::MagicByteMismatch, "magic_byte_mismatch"),
            (FetchError::SizeExceeded(100), "size_exceeded"),
            (
                FetchError::TranscodeFailed("decode failed".into()),
                "transcode_failed",
            ),
        ];
        for (err, expected_kind) in representatives {
            assert_eq!(err.kind(), *expected_kind);
            assert!(
                PERMANENT_KINDS.contains(expected_kind),
                "FetchError::kind() value {expected_kind:?} should be in PERMANENT_KINDS"
            );
        }
        assert!(
            PERMANENT_KINDS.contains(&"invalid_url"),
            "synthesized 'invalid_url' kind must be in PERMANENT_KINDS"
        );
    }

    async fn test_actor() -> ActorRef<DbActor> {
        use kameo::actor::Spawn;
        let db = crate::db::Database::in_memory("test-profile-backfill")
            .await
            .expect("create test database");
        let db = std::sync::Arc::new(db);
        crate::db::MigrationRunner::global()
            .run(&db)
            .await
            .expect("run migrations");
        DbActor::spawn(DbActor::new((*db).clone()))
    }

    async fn seed_user(actor: &ActorRef<DbActor>, jid: &str, tenant: &str, name: &str) {
        actor
            .ask(DbExecute {
                sql: "INSERT INTO users \
                      (jid, username, xmpp_localpart, localpart_key, display_name, tenant_id, created_at, updated_at) \
                      VALUES (?, 'alice', 'alice', 'alice', ?, ?, 'now', 'now')"
                    .to_string(),
                params: vec![jid.into(), name.into(), tenant.into()],
            })
            .await
            .expect("seed user");
    }

    /// The same localpart at two tenants is two accounts: the backfill reads
    /// each under its own stored JID, and one account's throttle state does
    /// not throttle the other.
    #[tokio::test]
    async fn load_users_names_each_tenants_account_by_its_own_jid() {
        let actor = test_actor().await;
        seed_user(&actor, "alice@waddle.social", "waddle.social", "Alice A").await;
        seed_user(&actor, "alice@b.test", "b.test", "Alice B").await;

        let mut rows = load_users(&actor).await.expect("load users");
        rows.sort_by(|a, b| a.jid.cmp(&b.jid));
        let jids: Vec<&str> = rows.iter().map(|row| row.jid.as_str()).collect();
        assert_eq!(jids, ["alice@b.test", "alice@waddle.social"]);
        assert_eq!(rows[0].display_name.as_deref(), Some("Alice B"));
        assert_eq!(rows[1].display_name.as_deref(), Some("Alice A"));
        assert!(rows.iter().all(|row| row.last_attempt_at.is_none()));

        persist_attempt(&actor, "alice@b.test", Utc::now(), Some("invalid_url"))
            .await
            .expect("persist attempt");
        let mut rows = load_users(&actor).await.expect("reload users");
        rows.sort_by(|a, b| a.jid.cmp(&b.jid));
        assert_eq!(rows[0].last_error.as_deref(), Some("invalid_url"));
        assert!(
            rows[1].last_attempt_at.is_none() && rows[1].last_error.is_none(),
            "alice@waddle.social must not inherit alice@b.test's attempt state"
        );
    }
}
