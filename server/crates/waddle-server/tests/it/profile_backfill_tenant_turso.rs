//! The OIDC profile backfill on per-tenant Turso storage (ADR-0022).
//!
//! The backfill publishes several accounts' PEP profiles concurrently from
//! one task. `TenantDb` identifies a write transaction's holder by task, so
//! when sibling publishes were polled from the same task, one account's open
//! write transaction made the next account's pubsub write fail with
//! `re-entrant transaction` instead of queueing behind it. Each account's
//! publish must have a re-entrancy identity of its own.
#![cfg(feature = "test-support")]

use std::time::{Duration, Instant};

use waddle_ws_test_support::{sql_params, TestServer};

const ACCOUNTS: usize = 12;
const BACKFILL_DEADLINE: Duration = Duration::from_secs(60);

fn account_jid(index: usize) -> String {
    format!("backfill{index}@localhost")
}

#[tokio::test]
async fn concurrent_backfill_publishes_do_not_collide_on_one_tenant() {
    let dir = tempfile::tempdir().expect("temp dir");
    let database_url = format!(
        "sqlite://{}?mode=rwc",
        dir.path().join("global.db").display()
    );

    // First boot: provision the tenant's database and seed accounts that
    // carry a display name, as an identity provider's claims leave them.
    let first = TestServer::start_persistent_with_extra_envs(&database_url, &[], &[]);
    for index in 0..ACCOUNTS {
        let jid = account_jid(index);
        let affected = first
            .sql_execute(
                "INSERT INTO users \
                 (jid, username, xmpp_localpart, localpart_key, display_name, tenant_id, \
                  created_at, updated_at) \
                 VALUES (?, ?, ?, ?, ?, 'localhost', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                &sql_params![
                    jid.clone(),
                    format!("backfill{index}"),
                    format!("backfill{index}"),
                    format!("backfill{index}"),
                    format!("Backfill {index}"),
                ],
            )
            .await;
        assert_eq!(affected, 1, "seeded {jid}");
    }
    drop(first);

    // Second boot on the same files: the startup backfill publishes every
    // seeded account's profile with bounded concurrency.
    let second = TestServer::start_persistent_with_extra_envs(&database_url, &[], &[]);
    let deadline = Instant::now() + BACKFILL_DEADLINE;
    let attempts = loop {
        let rows = second
            .sql_query(
                "SELECT user_jid, last_error FROM user_avatar_fetch_state ORDER BY user_jid",
                &[],
            )
            .await;
        if rows.len() >= ACCOUNTS || Instant::now() > deadline {
            break rows;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    };
    assert_eq!(
        attempts.len(),
        ACCOUNTS,
        "the backfill recorded an attempt for every account before the deadline"
    );
    let failed: Vec<(&str, &str)> = attempts
        .iter()
        .filter_map(|row| Some((row.get_str(0), row.get_str_opt(1)?)))
        .collect();
    assert!(
        failed.is_empty(),
        "no account's profile publish may fail: {failed:?}"
    );

    // Every account's vCard4 reached pubsub storage.
    let published = second
        .sql_query(
            "SELECT count(DISTINCT owner_jid) FROM pubsub_items \
             WHERE node_name = 'urn:xmpp:vcard4' AND owner_jid LIKE 'backfill%@localhost'",
            &[],
        )
        .await;
    assert_eq!(published[0].get_i64(0), ACCOUNTS as i64);
}
