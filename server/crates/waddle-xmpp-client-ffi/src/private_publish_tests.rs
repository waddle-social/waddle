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
