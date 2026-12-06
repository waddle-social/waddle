use super::Deps;
use jid::BareJid;
use tracing::{debug, warn};
use waddle_xmpp::ingress::{InboxProjectionMutation, IngressEffectIntent};
use waddle_xmpp::xep::{CallThreadDuration, CallThreadMedia};
use waddle_xmpp_core::mam::ThreadId;
use waddle_xmpp_core::xep0359::StanzaId;

pub(super) async fn project_direct_call_thread_anchor(
    deps: &Deps<'_>,
    owner: BareJid,
    peer: BareJid,
    thread_id: String,
    stanza_id: String,
    media: CallThreadMedia,
    last_updated: i64,
) {
    let Some(_) = deps.inbox_of(&owner) else {
        debug!(
            owner = %owner,
            peer = %peer,
            "ProjectDirectCallThreadAnchor: no inbox_storage in Deps; skipping"
        );
        return;
    };

    let Some(thread_id) = ThreadId::try_new(thread_id) else {
        warn!(owner = %owner, peer = %peer, "ProjectDirectCallThreadAnchor: invalid thread id");
        return;
    };
    let mutation = InboxProjectionMutation::DirectCallThreadAnchor {
        peer: peer.clone(),
        thread_id,
        archive_stanza_id: StanzaId::new(stanza_id, jid::Jid::from(owner.clone())),
        media,
        last_updated,
    };
    let planned = super::effects::direct::planned_durable(
        super::effects::direct::DurableDirectEffect::DmCallThreadProjection {
            owner: owner.clone(),
            mutation: Box::new(mutation.clone()),
        },
    );
    match deps.effects.execute(planned, deps).await {
        super::effects::EffectOutcome::Completed | super::effects::EffectOutcome::Inbox(Ok(_)) => {
            deps.capture_intent(IngressEffectIntent::InboxProject { owner, mutation });
        }
        super::effects::EffectOutcome::Inbox(Err(error)) => {
            warn!(%owner, %peer, %error, "ProjectDirectCallThreadAnchor: inbox upsert failed")
        }
        _ => {}
    }
}

pub(super) async fn mark_direct_call_thread_ended(
    deps: &Deps<'_>,
    peer_a: BareJid,
    peer_b: BareJid,
    thread_id: String,
    ended: chrono::DateTime<chrono::Utc>,
    duration: CallThreadDuration,
) {
    let Some(_) = deps.inbox_of(&peer_a) else {
        debug!(
            peer_a = %peer_a,
            peer_b = %peer_b,
            "MarkDirectCallThreadEnded: no inbox_storage in Deps; skipping"
        );
        return;
    };

    let Some(thread_id) = ThreadId::try_new(thread_id) else {
        warn!("MarkDirectCallThreadEnded: invalid thread id");
        return;
    };
    for (owner, partner) in [(peer_a.clone(), peer_b.clone()), (peer_b, peer_a)] {
        // A peer at another server keeps its inbox there: only the side
        // this deployment serves is projected, so that a remote peer's
        // `finish` ends the thread in the local account's inbox alone.
        if !deps.serves_in_home(&owner) {
            continue;
        }
        let mutation = InboxProjectionMutation::DirectCallThreadEnded {
            peer: partner.clone(),
            thread_id: thread_id.clone(),
            ended,
            duration: duration.clone(),
        };
        let planned = super::effects::direct::planned_durable(
            super::effects::direct::DurableDirectEffect::DmCallThreadProjection {
                owner: owner.clone(),
                mutation: Box::new(mutation.clone()),
            },
        );
        match deps.effects.execute(planned, deps).await {
            super::effects::EffectOutcome::Completed
            | super::effects::EffectOutcome::Inbox(Ok(_)) => {
                deps.capture_intent(IngressEffectIntent::InboxProject { owner, mutation });
            }
            super::effects::EffectOutcome::Inbox(Err(error)) => {
                warn!(%owner, %partner, %error, "MarkDirectCallThreadEnded: inbox update failed")
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::ingress::IngressEffectCapture;
    use waddle_xmpp::inbox::storage::{InMemoryInboxStorage, InboxStorage};
    use waddle_xmpp::mam::storage::InMemoryMamStorage;
    use waddle_xmpp::mam::MamStorage;
    use waddle_xmpp::registry::ConnectionRegistry;
    use waddle_xmpp::xep::CallThreadDuration;

    #[tokio::test]
    async fn plans_call_thread_projection_without_writing_inbox() {
        let registry = ConnectionRegistry::new();
        let mam: Arc<dyn MamStorage> = Arc::new(InMemoryMamStorage::new());
        let inbox: Arc<dyn InboxStorage> = Arc::new(InMemoryInboxStorage::new());
        let sink = super::super::effects::PlanSink::new();
        let mut deps = Deps::test_with_storage(&registry, &mam, &inbox);
        deps.effects = &sink;
        let owner: BareJid = "alice@example.com".parse().expect("owner");
        let peer: BareJid = "bob@example.com".parse().expect("peer");
        project_direct_call_thread_anchor(
            &deps,
            owner.clone(),
            peer.clone(),
            "call-1".to_owned(),
            "archive-1".to_owned(),
            CallThreadMedia::audio_video(),
            123,
        )
        .await;
        assert!(inbox
            .list_threads(&owner, &peer)
            .await
            .expect("read inbox")
            .is_empty());
        let planned = sink.snapshot();
        assert_eq!(planned.len(), 1);
        assert!(matches!(&planned[0].effect,
            super::super::effects::Effect::Durable(super::super::effects::DurableEffect::Direct(
                super::super::effects::direct::DurableDirectEffect::DmCallThreadProjection { owner: planned_owner, .. }
            )) if planned_owner == &owner));
        assert_eq!(planned[0].dependencies.len(), 1);
    }

    #[tokio::test]
    async fn records_committed_direct_call_thread_inbox_mutations() {
        let registry = ConnectionRegistry::new();
        let mam: Arc<dyn MamStorage> = Arc::new(InMemoryMamStorage::new());
        let inbox: Arc<dyn InboxStorage> = Arc::new(InMemoryInboxStorage::new());
        let capture = IngressEffectCapture::new();
        let deps = Deps::test_with_storage(&registry, &mam, &inbox)
            .with_ingress_effect_capture(Some(capture.clone()));
        let owner: BareJid = "alice@example.com".parse().expect("owner");
        let peer: BareJid = "bob@example.com".parse().expect("peer");

        project_direct_call_thread_anchor(
            &deps,
            owner.clone(),
            peer.clone(),
            "call-thread-1".to_owned(),
            "archive-1".to_owned(),
            CallThreadMedia::audio_video(),
            1_752_768_000,
        )
        .await;
        mark_direct_call_thread_ended(
            &deps,
            owner.clone(),
            peer.clone(),
            "call-thread-1".to_owned(),
            chrono::DateTime::parse_from_rfc3339("2025-07-27T12:00:00Z")
                .expect("timestamp")
                .with_timezone(&chrono::Utc),
            CallThreadDuration::parse("PT1M").expect("duration"),
        )
        .await;

        let intents = capture.snapshot().intents;
        assert!(intents.iter().any(|intent| matches!(
            intent,
            IngressEffectIntent::InboxProject {
                owner: intent_owner,
                mutation: InboxProjectionMutation::DirectCallThreadAnchor {
                    peer: intent_peer,
                    thread_id,
                    archive_stanza_id,
                    media,
                    last_updated,
                },
            } if intent_owner == &owner
                && intent_peer == &peer
                && thread_id.as_str() == "call-thread-1"
                && archive_stanza_id.id == "archive-1"
                && *media == CallThreadMedia::audio_video()
                && *last_updated == 1_752_768_000
        )));
        assert_eq!(
            intents
                .iter()
                .filter(|intent| matches!(
                    intent,
                    IngressEffectIntent::InboxProject {
                        mutation: InboxProjectionMutation::DirectCallThreadEnded { .. },
                        ..
                    }
                ))
                .count(),
            2,
            "each successful owner update is captured separately",
        );
    }
}
