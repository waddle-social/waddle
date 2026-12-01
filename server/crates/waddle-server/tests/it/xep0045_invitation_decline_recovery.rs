//! XEP-0045 §7.8.2 decline recovery through the public server test-support API.

#![cfg(feature = "test-support")]

#[path = "ingress_support.rs"]
pub mod ingress_support;

use ingress_support::IngressFixture;
use sha2::{Digest, Sha256};
use std::sync::Arc;
use std::time::Duration;
use waddle_server::db::{DatabaseConfig, DatabasePool, PoolConfig};
use waddle_server::ingress::commit::commit_submission;
use waddle_server::ingress::RecoveryEnvironment;
use waddle_server::ingress_substrate::EffectReceiptKind;
use waddle_server::ingress_uow::{CanonicalMessageRepository, EffectReceiptRepository};
use waddle_server::test_support::{
    claim_invite, create_test_session, list_invites, record_invite_at, register_test_connection,
    websocket_state_with_ingress_factory, OutstandingInvite, RecordOutcome,
};
use waddle_xmpp::ingress::IngressEffectIntent;
use waddle_xmpp::Stanza;

#[derive(Clone, Copy)]
enum PartialDeclineReceipt {
    Route,
    Fallback,
}

/// Wait until a full maintenance pass finished with `outcome=complete` after `passes_before` and the
/// expected number of canonical rows is terminal. Terminalization runs before
/// recovery inside one pass, so the terminal count alone would not prove the
/// pass's recovery phase finished.
async fn wait_for_pass(
    metrics: &waddle_xmpp::telemetry::test_support::MetricsTestGuard,
    passes_before: u64,
    fixture: &IngressFixture,
    expected_terminal: i64,
) {
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let passes = metrics
                .counter_sum(
                    "ingress.maintenance.runs",
                    &[("phase", "pass"), ("outcome", "complete")],
                )
                .unwrap_or(0);
            if passes > passes_before
                && fixture
                    .count("ingress_messages WHERE terminal_at IS NOT NULL")
                    .await
                    == expected_terminal
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("maintenance pass terminalizes the recovered submission");
}

async fn assert_family_recovered(fixture: &IngressFixture, key: waddle_xmpp::ingress::MessageKey) {
    let mut transaction = fixture.uow.begin().await.expect("inspect recovery");
    assert!(
        EffectReceiptRepository::receipts_complete(&mut transaction, key)
            .await
            .expect("receipts complete")
    );
    assert!(
        CanonicalMessageRepository::is_terminal(&mut transaction, key)
            .await
            .expect("terminal")
    );
    transaction.commit().await.expect("inspection commit");
    let receipts = fixture
        .optional_text(&format!(
            "SELECT CAST(COUNT(*) AS TEXT) FROM ingress_effect_receipts WHERE message_key = '{}'",
            key.to_storage()
        ))
        .await
        .expect("receipt count");
    assert_eq!(receipts.parse::<i64>().expect("integer receipt count"), 3);
}
