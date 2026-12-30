//! The status preference and story reads are private PEP data: the body each
//! public verb delegates to must probe the account for publish-options before it publishes,
//! and publish nothing where the probe says no.

use crate::messaging_verbs::publish_options_gate_tests::{
    account, assert_probed_account_then_published, supporting_probe, unsupporting_probe,
    RecordingDriver,
};
use crate::status_preference::{publish_status_preference_with, WaddleStatusPreference};
use crate::stories::publish_story_reads_with;
use crate::WaddleError;
use waddle_xmpp_core::waddle_story_reads::StoryReads;

#[tokio::test]
async fn the_status_preference_is_published_after_probing_the_account() {
    let driver = RecordingDriver::new(Some(supporting_probe()));

    publish_status_preference_with(&driver, &account(), WaddleStatusPreference::Automatic)
        .await
        .expect("published");

    assert_probed_account_then_published(
        &driver.sent(),
        waddle_xmpp_core::waddle_status_preference::PEP_NODE_WADDLE_STATUS_PREFERENCE,
    );
}

#[tokio::test]
async fn the_status_preference_is_not_published_without_publish_options() {
    let driver = RecordingDriver::new(Some(unsupporting_probe()));

    let result =
        publish_status_preference_with(&driver, &account(), WaddleStatusPreference::Automatic)
            .await;

    assert!(matches!(result, Err(WaddleError::Stanza { .. })));
    assert_eq!(driver.sent().len(), 1, "only the probe was sent");
}

#[tokio::test]
async fn story_reads_are_published_after_probing_the_account() {
    let driver = RecordingDriver::new(Some(supporting_probe()));

    publish_story_reads_with(&driver, &account(), &StoryReads::default())
        .await
        .expect("published");

    assert_probed_account_then_published(
        &driver.sent(),
        waddle_xmpp_core::waddle_story_reads::PEP_NODE_WADDLE_STORY_READS,
    );
}

#[tokio::test]
async fn story_reads_are_not_published_without_publish_options() {
    let driver = RecordingDriver::new(Some(unsupporting_probe()));

    let result = publish_story_reads_with(&driver, &account(), &StoryReads::default()).await;

    assert!(matches!(result, Err(WaddleError::Stanza { .. })));
    assert_eq!(driver.sent().len(), 1, "only the probe was sent");
}

#[tokio::test]
async fn a_bookmark_write_is_allowed_where_the_account_advertises_publish_options() {
    let driver = RecordingDriver::new(Some(supporting_probe()));

    crate::messaging_verbs::require_private_storage(&driver)
        .await
        .expect("allowed");

    let sent = driver.sent();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].attr("to"), None, "asks the account itself");
}

#[tokio::test]
async fn a_bookmark_write_is_refused_without_publish_options_or_when_the_probe_fails() {
    let unsupported = RecordingDriver::new(Some(unsupporting_probe()));
    assert!(matches!(
        crate::messaging_verbs::require_private_storage(&unsupported).await,
        Err(WaddleError::Stanza { ref condition, .. }) if condition == "feature-not-implemented"
    ));

    let failing = RecordingDriver::new(None);
    assert_eq!(
        crate::messaging_verbs::require_private_storage(&failing).await,
        Err(WaddleError::NotConnected)
    );
}
