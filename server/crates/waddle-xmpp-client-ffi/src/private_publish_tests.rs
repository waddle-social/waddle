//! The status preference and story reads are private PEP data: the body each
//! public verb delegates to must probe the account's server for publish-options before it
//! publishes, and publish nothing where the probe says no.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Waker};

use minidom::Element;
use tokio::sync::{watch, Mutex, Semaphore};
use tokio::time::{timeout, Instant};
use waddle_xmpp_client::push::CommandDriver;
use waddle_xmpp_client::story_reads::build_story_reads_publish_iq;
use waddle_xmpp_client::ClientResult;
use waddle_xmpp_core::waddle_story_reads::StoryReads;

use crate::messaging_verbs::publish_options_gate_tests::{
    account, assert_probed_server_then_published, supporting_probe, unsupporting_probe,
    RecordingDriver,
};
use crate::messaging_verbs::IQ_TIMEOUT;
use crate::status_preference::{publish_status_preference_with, WaddleStatusPreference};
use crate::stories::{publish_story_reads_with, story_reads_from_ffi, WaddleStoryRead};
use crate::{replace_session, LiveSession, WaddleError};

#[tokio::test]
async fn the_status_preference_is_published_after_probing_the_server() {
    let session = LiveSession::new(RecordingDriver::new(Some(supporting_probe())));

    publish_status_preference_with(&session, &account(), WaddleStatusPreference::Automatic)
        .await
        .expect("published");

    assert_probed_server_then_published(
        &session.driver.sent(),
        waddle_xmpp_core::waddle_status_preference::PEP_NODE_WADDLE_STATUS_PREFERENCE,
    );
}

#[tokio::test]
async fn the_status_preference_is_not_published_without_publish_options() {
    let session = LiveSession::new(RecordingDriver::new(Some(unsupporting_probe())));

    let result =
        publish_status_preference_with(&session, &account(), WaddleStatusPreference::Automatic)
            .await;

    assert!(matches!(result, Err(WaddleError::Stanza { .. })));
    assert_eq!(session.driver.sent().len(), 1, "only the probe was sent");
}

#[tokio::test]
async fn story_reads_are_published_after_probing_the_server() {
    let session = LiveSession::new(RecordingDriver::new(Some(supporting_probe())));

    publish_story_reads_with(&session, &account(), &StoryReads::default())
        .await
        .expect("published");

    assert_probed_server_then_published(
        &session.driver.sent(),
        waddle_xmpp_core::waddle_story_reads::PEP_NODE_WADDLE_STORY_READS,
    );
}

#[tokio::test]
async fn story_reads_are_not_published_without_publish_options() {
    let session = LiveSession::new(RecordingDriver::new(Some(unsupporting_probe())));

    let result = publish_story_reads_with(&session, &account(), &StoryReads::default()).await;

    assert!(matches!(result, Err(WaddleError::Stanza { .. })));
    assert_eq!(session.driver.sent().len(), 1, "only the probe was sent");
}

/// Release each reply explicitly to test ordering without wall-clock sleeps.
struct Delayed {
    recording: RecordingDriver,
    replies: Semaphore,
}

impl Delayed {
    fn new(replies: usize) -> Self {
        Self {
            recording: RecordingDriver::new(Some(supporting_probe())),
            replies: Semaphore::new(replies),
        }
    }
}

impl CommandDriver for Delayed {
    async fn send_iq(&self, iq: Element) -> ClientResult<Element> {
        let reply = self.recording.send_iq(iq).await?;
        self.replies.acquire().await.expect("open").forget();
        Ok(reply)
    }
}

fn pending<F: Future>(future: Pin<&mut F>) {
    assert!(future
        .poll(&mut Context::from_waker(Waker::noop()))
        .is_pending());
}

fn seen(ids: &[&str]) -> StoryReads {
    story_reads_from_ffi(
        ids.iter()
            .map(|id| WaddleStoryRead {
                story_id: (*id).to_owned(),
                read_at_ms: 1_700_000_000_000,
            })
            .collect(),
    )
    .expect("valid story reads")
}

#[tokio::test(start_paused = true)]
async fn a_newer_snapshot_waits_through_both_earlier_iqs() {
    let session = LiveSession::new(Delayed::new(0));
    let account = account();
    let first = seen(&["a"]);
    let both = seen(&["a", "b"]);
    let mut older = Box::pin(publish_story_reads_with(&session, &account, &first));
    let mut newer = Box::pin(publish_story_reads_with(&session, &account, &both));

    pending(older.as_mut());
    pending(newer.as_mut());
    assert_eq!(
        session.driver.recording.sent().len(),
        1,
        "only the first probe"
    );
    session.driver.replies.add_permits(1);
    pending(older.as_mut());
    pending(newer.as_mut());
    assert_eq!(
        session.driver.recording.sent().len(),
        2,
        "waiting for the first publish"
    );

    session.driver.replies.add_permits(3);
    older.await.expect("first publish");
    newer.await.expect("second publish");
    let sent = session.driver.recording.sent();
    assert_eq!(sent.len(), 4);
    for (iq, snapshot) in [(&sent[1], &first), (&sent[3], &both)] {
        let id = iq.attr("id").expect("publish id");
        assert_eq!(*iq, build_story_reads_publish_iq(id, snapshot));
    }
}

#[tokio::test(start_paused = true)]
async fn canceling_a_probe_releases_the_next_write() {
    let session = LiveSession::new(Delayed::new(0));
    let account = account();
    let reads = seen(&["a"]);
    let write = || publish_story_reads_with(&session, &account, &reads);
    let mut first = Box::pin(write());
    let mut second = Box::pin(write());
    pending(first.as_mut());
    pending(second.as_mut());
    drop(first);
    session.driver.replies.add_permits(2);
    second.await.expect("second completes without the first");
    assert_eq!(session.driver.recording.sent().len(), 3);
}

#[tokio::test(start_paused = true)]
async fn reconnect_invalidates_the_old_probe_and_queued_snapshot() {
    let old = Arc::new(LiveSession::new(Delayed::new(0)));
    let current = Mutex::new(Some(Arc::clone(&old)));
    let account = account();
    let reads = seen(&["a"]);
    let mut first = Box::pin(publish_story_reads_with(&old, &account, &reads));
    let mut second = Box::pin(publish_story_reads_with(&old, &account, &reads));
    pending(first.as_mut());
    pending(second.as_mut());
    let new = Arc::new(LiveSession::new(Delayed::new(2)));
    replace_session(&current, Some(Arc::clone(&new))).await;
    publish_story_reads_with(&new, &account, &reads)
        .await
        .expect("independent queue");

    old.driver.replies.add_permits(4);
    assert_eq!(first.await, Err(WaddleError::NotConnected));
    assert_eq!(second.await, Err(WaddleError::NotConnected));
    assert_eq!(old.driver.recording.sent().len(), 1, "only the old probe");
    assert_eq!(
        new.driver.recording.sent().len(),
        2,
        "only the new snapshot"
    );
}

#[tokio::test(start_paused = true)]
async fn both_phases_are_bounded_even_if_the_driver_never_accepts_the_iq() {
    for permits in [0, 1] {
        let session = LiveSession::new(Delayed::new(permits));
        let start = Instant::now();
        let result = timeout(
            IQ_TIMEOUT * 2,
            publish_status_preference_with(&session, &account(), WaddleStatusPreference::Automatic),
        )
        .await
        .expect("per-IQ timeout");
        assert_eq!(result, Err(WaddleError::Timeout));
        assert_eq!(session.driver.recording.sent().len(), permits + 1);
        assert!(start.elapsed() < IQ_TIMEOUT * 2);

        let session = LiveSession::new(Delayed::new(permits));
        let start = Instant::now();
        let result = publish_story_reads_with(&session, &account(), &seen(&["a"])).await;
        assert_eq!(result, Err(WaddleError::Timeout));
        assert_eq!(session.driver.recording.sent().len(), permits + 1);
        assert!(start.elapsed() < IQ_TIMEOUT * 2);
    }
}

#[tokio::test(start_paused = true)]
async fn queue_wait_does_not_extend_the_two_iq_deadline() {
    let session = LiveSession::new(Delayed::new(1));
    let hold = session.story_writes.lock().await;
    let reads = seen(&["a"]);
    let account = account();
    let start = Instant::now();
    let mut write = Box::pin(publish_story_reads_with(&session, &account, &reads));
    pending(write.as_mut());
    tokio::time::advance(IQ_TIMEOUT + IQ_TIMEOUT / 2).await;
    drop(hold);
    pending(write.as_mut());
    assert_eq!(session.driver.recording.sent().len(), 2);
    assert_eq!(write.await, Err(WaddleError::Timeout));
    assert_eq!(start.elapsed(), IQ_TIMEOUT * 2);
}

struct RetiringProbe {
    recording: RecordingDriver,
    retired: tokio::sync::watch::Sender<bool>,
}

impl CommandDriver for RetiringProbe {
    async fn send_iq(&self, iq: Element) -> ClientResult<Element> {
        let reply = self.recording.send_iq(iq).await?;
        self.retired.send_replace(true);
        Ok(reply)
    }
}

fn retiring_session() -> LiveSession<RetiringProbe> {
    let retired = tokio::sync::watch::Sender::new(false);
    LiveSession {
        driver: RetiringProbe {
            recording: RecordingDriver::new(Some(supporting_probe())),
            retired: retired.clone(),
        },
        story_writes: Mutex::new(()),
        status_writes: Mutex::new(()),
        admission: tokio::sync::RwLock::new(()),
        retired,
    }
}

#[tokio::test(start_paused = true)]
async fn retirement_during_a_ready_status_probe_stops_the_publish() {
    let session = retiring_session();
    let result =
        publish_status_preference_with(&session, &account(), WaddleStatusPreference::Automatic)
            .await;
    assert_eq!(result, Err(WaddleError::NotConnected));
    assert_eq!(session.driver.recording.sent().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn retirement_during_a_ready_probe_stops_the_publish_in_the_same_poll() {
    let session = retiring_session();
    let result = publish_story_reads_with(&session, &account(), &seen(&["a"])).await;
    assert_eq!(result, Err(WaddleError::NotConnected));
    assert_eq!(session.driver.recording.sent().len(), 1);
}

/// Attempt a session switch between resuming the send and accepting it.
/// There must be no point here where a replacement can overtake enqueue.
struct ContendedPublish {
    recording: RecordingDriver,
    slot: std::sync::Weak<crate::SessionSlot<Self>>,
}

impl CommandDriver for ContendedPublish {
    async fn send_iq(&self, iq: Element) -> ClientResult<Element> {
        if iq.attr("type") == Some("set") {
            tokio::task::yield_now().await;
            let slot = self.slot.upgrade().expect("live slot");
            let mut retire = std::pin::pin!(replace_session(&slot, None));
            pending(retire.as_mut());
        }
        self.recording.send_iq(iq).await
    }
}

#[tokio::test(start_paused = true)]
async fn session_replacement_cannot_interleave_with_the_enqueue_poll() {
    let slot = Arc::new(Mutex::new(None));
    let session = Arc::new(LiveSession::new(ContendedPublish {
        recording: RecordingDriver::new(Some(supporting_probe())),
        slot: Arc::downgrade(&slot),
    }));
    replace_session(&slot, Some(Arc::clone(&session))).await;
    publish_status_preference_with(&session, &account(), WaddleStatusPreference::Automatic)
        .await
        .expect("the client accepts the write before retirement");
    assert_eq!(session.driver.recording.sent().len(), 2);
    replace_session(&slot, None).await;
    assert!(*session.retired.borrow());
}

/// The driver cannot accept a publish until there is queue capacity.
struct BlockedPublish {
    recording: RecordingDriver,
    capacity: Semaphore,
}

impl CommandDriver for BlockedPublish {
    async fn send_iq(&self, iq: Element) -> ClientResult<Element> {
        if iq.attr("type") == Some("set") {
            self.capacity.acquire().await.expect("open").forget();
        }
        self.recording.send_iq(iq).await
    }
}

#[tokio::test(start_paused = true)]
async fn an_old_status_cannot_overtake_a_reset_on_a_new_session() {
    let old = Arc::new(LiveSession::new(BlockedPublish {
        recording: RecordingDriver::new(Some(supporting_probe())),
        capacity: Semaphore::new(0),
    }));
    let current = Mutex::new(Some(Arc::clone(&old)));
    let account = account();
    let manual = WaddleStatusPreference::Manual {
        status: crate::WaddleManualStatus::Away,
    };
    let mut first = Box::pin(publish_status_preference_with(&old, &account, manual));
    let mut queued = Box::pin(publish_status_preference_with(
        &old,
        &account,
        WaddleStatusPreference::Automatic,
    ));
    pending(first.as_mut());
    pending(queued.as_mut());
    assert_eq!(old.driver.recording.sent().len(), 1, "only the first probe");

    let new = Arc::new(LiveSession::new(BlockedPublish {
        recording: RecordingDriver::new(Some(supporting_probe())),
        capacity: Semaphore::new(1),
    }));
    replace_session(&current, Some(Arc::clone(&new))).await;
    publish_status_preference_with(&new, &account, WaddleStatusPreference::Automatic)
        .await
        .expect("new session resets status");
    old.driver.capacity.add_permits(2);
    assert_eq!(first.await, Err(WaddleError::NotConnected));
    assert_eq!(queued.await, Err(WaddleError::NotConnected));
    assert_eq!(old.driver.recording.sent().len(), 1);
    assert_eq!(new.driver.recording.sent().len(), 2);
}

#[tokio::test(start_paused = true)]
async fn replacement_cancels_a_publish_still_waiting_for_capacity() {
    let make_session = |capacity| {
        Arc::new(LiveSession::new(BlockedPublish {
            recording: RecordingDriver::new(Some(supporting_probe())),
            capacity: Semaphore::new(capacity),
        }))
    };
    let old = make_session(0);
    let current = Mutex::new(Some(Arc::clone(&old)));
    let account = account();
    let reads = seen(&["a"]);
    let mut write = Box::pin(publish_story_reads_with(&old, &account, &reads));
    pending(write.as_mut());
    assert_eq!(old.driver.recording.sent().len(), 1);

    let new = make_session(1);
    replace_session(&current, Some(Arc::clone(&new))).await;
    publish_story_reads_with(&new, &account, &seen(&["a", "b"]))
        .await
        .expect("replacement writes");
    old.driver.capacity.add_permits(1);
    assert_eq!(write.await, Err(WaddleError::NotConnected));
    assert_eq!(old.driver.recording.sent().len(), 1, "old set never queued");
    assert_eq!(new.driver.recording.sent().len(), 2);
}

/// Queues a publish as the native handle does, and keeps the fence it came with.
struct QueuedPublish {
    recording: RecordingDriver,
    fence: std::sync::Mutex<Option<watch::Receiver<bool>>>,
}

impl CommandDriver for QueuedPublish {
    async fn send_iq(&self, iq: Element) -> ClientResult<Element> {
        self.recording.send_iq(iq).await
    }

    async fn send_iq_unless_retired(
        &self,
        iq: Element,
        retired: watch::Receiver<bool>,
    ) -> ClientResult<Element> {
        if iq.attr("type") == Some("set") {
            *self.fence.lock().expect("fence") = Some(retired);
            std::future::pending::<()>().await;
        }
        self.recording.send_iq(iq).await
    }
}

/// The caller may run late after a replacement, so a queued publish must
/// carry the retirement itself.
#[tokio::test(start_paused = true)]
async fn replacement_fences_a_queued_publish_before_its_caller_runs() {
    let old = Arc::new(LiveSession::new(QueuedPublish {
        recording: RecordingDriver::new(Some(supporting_probe())),
        fence: std::sync::Mutex::default(),
    }));
    let current = Mutex::new(Some(Arc::clone(&old)));
    let account = account();
    let reads = seen(&["a"]);
    let mut write = Box::pin(publish_story_reads_with(&old, &account, &reads));
    pending(write.as_mut());
    let fence = old.driver.fence.lock().expect("fence").clone();
    let fence = fence.expect("the publish was queued with a fence");
    assert!(!*fence.borrow());

    replace_session(&current, None).await;

    assert!(*fence.borrow(), "fenced while the caller has not run");
    assert_eq!(write.await, Err(WaddleError::NotConnected));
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
