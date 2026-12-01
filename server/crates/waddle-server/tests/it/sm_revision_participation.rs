//! Real portable-store coverage for the unselected SM revision boundary.
use std::time::Duration;

use uuid::Uuid;
use waddle_server::db::{Database, DatabaseConfig, DatabaseDriver};
use waddle_server::sm_persistence::revisioned::{
    Effect, Mutation, Readback, Request, RevisionError, RevisionedSmStorage,
};
use waddle_xmpp::auth::{
    AuthContextId, AuthContextVersion, AuthenticatedPrincipalRef, PrincipalAuthEpoch,
};
use waddle_xmpp::pending_delivery::SmSessionId;
use waddle_xmpp::stream_management::persistence::{
    IngressCustodyDisposition, PersistedDetachedAppend, PersistedIngressAppend, PersistedSession,
    PersistedUnackedStanza, SmAckWindow, SmAcknowledgementMode, SmReplayPayload,
};
use waddle_xmpp::stream_management::{SmIngressAppendKey, SmIngressReceiptKind};
use waddle_xmpp::tombstone::TombstoneTarget;
use waddle_xmpp::Stanza;
use waddle_xmpp_core::OccupancySessionGeneration;

fn principal() -> AuthenticatedPrincipalRef {
    AuthenticatedPrincipalRef::new(
        "alice@example.com".parse().expect("bare JID"),
        AuthContextId::new(Uuid::new_v4()),
        AuthContextVersion::INITIAL,
        PrincipalAuthEpoch::INITIAL,
    )
}

fn session(stream: &str) -> PersistedSession {
    PersistedSession {
        stream_id: SmSessionId::new(stream),
        user_id: "alice".to_owned(),
        jid: "alice@example.com/web".parse().expect("full JID"),
        occupancy_session: OccupancySessionGeneration::mint(),
        inbound_count: 0,
        outbound_count: 1,
        last_acked: 0,
        replay_gap_through: None,
        max_resume_time: Some(60),
        detached_at: chrono::Utc::now(),
        max_resume_duration: Duration::from_secs(60),
        carbons_enabled: false,
        roster_interested: false,
        blocklist_interested: false,
        presence_available: false,
        presence_show: None,
        presence_status: None,
        presence_priority: 0,
        presence_payloads: Vec::new(),
    }
}

fn frame(stream: &SmSessionId, sequence: u32) -> PersistedUnackedStanza {
    let mut message = xmpp_parsers::message::Message::new(Some(
        "alice@example.com/web".parse().expect("recipient"),
    ));
    message.from = Some("bob@example.com/phone".parse().expect("sender"));
    message.id = Some(xmpp_parsers::message::Id(format!("frame-{sequence}")));
    message.bodies.insert(
        xmpp_parsers::message::Lang::new(),
        format!("frame-{sequence}"),
    );
    PersistedUnackedStanza {
        stream_id: stream.clone(),
        sequence,
        stanza: Box::new(Stanza::Message(message)).into(),
        original_receipt_at: chrono::Utc::now(),
        ingress_receipts: Vec::new(),
        provenance: Default::default(),
    }
}

fn proof(session: &PersistedSession, frame: &PersistedUnackedStanza) -> PersistedIngressAppend {
    PersistedIngressAppend {
        key: SmIngressAppendKey {
            message_key: waddle_xmpp::ingress::MessageKey::new(),
            kind: SmIngressReceiptKind::from_storage(1),
            semantic_identity_hash: [5; 32],
            resource: session.jid.clone(),
        },
        accepting_stream: session.stream_id.clone(),
        sequence: frame.sequence,
        appended_at: chrono::Utc::now(),
        payload: (*frame.stanza).clone(),
        original_receipt_at: frame.original_receipt_at,
        disposition: IngressCustodyDisposition::Pending,
    }
}

async fn exercise_watermarks_and_coverage(
    a: &RevisionedSmStorage,
    b: &RevisionedSmStorage,
    db: &Database,
    principal: &AuthenticatedPrincipalRef,
) {
    for (label, last) in [("normal", 0_u32), ("wrapped", u32::MAX - 1)] {
        // An empty replay suffix may still represent counted, unacknowledged
        // frames when the gap reaches the outbound watermark.
        let mut fully_gapped = session(&format!("revision-fully-gapped-{label}"));
        fully_gapped.last_acked = last;
        fully_gapped.outbound_count = last.wrapping_add(3);
        fully_gapped.replay_gap_through = Some(fully_gapped.outbound_count);
        let create = Request {
            id: Uuid::new_v4(),
            mutation: Mutation::Create {
                generation: Uuid::new_v4(),
                principal,
                session: &fully_gapped,
                unacked: &[],
                drained: &[],
            },
        };
        a.apply(&create).await.expect("create fully gapped stream");
        let captured = b
            .capture(&fully_gapped.stream_id)
            .await
            .expect("capture full gap");
        assert!(captured.unacked.is_empty());
        let retire = Request {
            id: Uuid::new_v4(),
            mutation: Mutation::Retire {
                revision: &captured.revision,
            },
        };
        assert!(matches!(
            a.apply(&retire).await,
            Err(RevisionError::OutstandingCustody)
        ));
        assert_eq!(
            b.readback(&retire)
                .await
                .expect("retire refusal has no receipt"),
            Readback::Unconfirmed
        );
        let partial = Request {
            id: Uuid::new_v4(),
            mutation: Mutation::Acknowledge {
                revision: &captured.revision,
                h: last.wrapping_add(2),
                mode: SmAcknowledgementMode::PreserveResumability,
            },
        };
        assert!(matches!(
            a.apply(&partial).await,
            Err(RevisionError::AcknowledgementBeyondExposure)
        ));
        let expose = Request {
            id: Uuid::new_v4(),
            mutation: Mutation::Expose {
                revision: &captured.revision,
                ordinal: captured.frontier.exposed() + 1,
            },
        };
        assert!(matches!(
            a.apply(&expose).await,
            Err(RevisionError::InvalidExposure)
        ));
        let covering = Request {
            id: Uuid::new_v4(),
            mutation: Mutation::Acknowledge {
                revision: &captured.revision,
                h: fully_gapped.outbound_count,
                mode: SmAcknowledgementMode::PreserveResumability,
            },
        };
        assert!(matches!(
            b.apply(&covering).await,
            Err(RevisionError::AcknowledgementBeyondExposure)
        ));
        let captured = a
            .capture(&fully_gapped.stream_id)
            .await
            .expect("capture unproved gap");
        assert_eq!(captured.session.last_acked, last);
        assert_eq!(
            captured.session.replay_gap_through,
            Some(fully_gapped.outbound_count)
        );
        let retire = Request {
            id: Uuid::new_v4(),
            mutation: Mutation::Retire {
                revision: &captured.revision,
            },
        };
        assert!(matches!(
            b.apply(&retire).await,
            Err(RevisionError::OutstandingCustody)
        ));

        let mut source = session(&format!("revision-gap-{label}"));
        source.last_acked = last;
        source.outbound_count = last.wrapping_add(3);
        source.replay_gap_through = Some(last.wrapping_add(2));
        let frames = vec![frame(&source.stream_id, source.outbound_count)];

        let mut missing_prefix = source.clone();
        missing_prefix.replay_gap_through = None;
        let bad = Request {
            id: Uuid::new_v4(),
            mutation: Mutation::Create {
                generation: Uuid::new_v4(),
                principal,
                session: &missing_prefix,
                unacked: &frames,
                drained: &[],
            },
        };
        assert!(matches!(
            a.apply(&bad).await,
            Err(RevisionError::InvalidInput)
        ));

        let mut internal_hole = source.clone();
        internal_hole.outbound_count = last.wrapping_add(4);
        internal_hole.replay_gap_through = Some(last.wrapping_add(1));
        let hole_frames = vec![
            frame(&source.stream_id, last.wrapping_add(2)),
            frame(&source.stream_id, last.wrapping_add(4)),
        ];
        let bad = Request {
            id: Uuid::new_v4(),
            mutation: Mutation::Create {
                generation: Uuid::new_v4(),
                principal,
                session: &internal_hole,
                unacked: &hole_frames,
                drained: &[],
            },
        };
        assert!(matches!(
            a.apply(&bad).await,
            Err(RevisionError::InvalidInput)
        ));

        let valid = Request {
            id: Uuid::new_v4(),
            mutation: Mutation::Create {
                generation: Uuid::new_v4(),
                principal,
                session: &source,
                unacked: &frames,
                drained: &[],
            },
        };
        a.apply(&valid)
            .await
            .expect("create complete gapped suffix");
        let captured = b
            .capture(&source.stream_id)
            .await
            .expect("capture valid suffix");
        for regressed_gap in [None, Some(last.wrapping_add(1))] {
            let mut proposed = captured.session.clone();
            proposed.replay_gap_through = regressed_gap;
            let snapshot = Request {
                id: Uuid::new_v4(),
                mutation: Mutation::Snapshot {
                    revision: &captured.revision,
                    session: &proposed,
                    unacked: &captured.unacked,
                    drained: &[],
                },
            };
            assert!(matches!(
                a.apply(&snapshot).await,
                Err(RevisionError::InvalidInput)
            ));
            proposed.outbound_count = proposed.outbound_count.wrapping_add(1);
            let append = PersistedDetachedAppend {
                stanza: frame(&source.stream_id, proposed.outbound_count),
                session: proposed,
                evicted_sequences: Vec::new(),
                ingress_append: None,
                new_delivery: false,
            };
            let request = Request {
                id: Uuid::new_v4(),
                mutation: Mutation::Append {
                    revision: &captured.revision,
                    append: &append,
                },
            };
            assert!(matches!(
                a.apply(&request).await,
                Err(RevisionError::InvalidInput)
            ));
        }
        let mut next = captured.session.clone();
        next.outbound_count = next.outbound_count.wrapping_add(1);
        let append = PersistedDetachedAppend {
            stanza: frame(&source.stream_id, next.outbound_count),
            session: next,
            evicted_sequences: Vec::new(),
            ingress_append: None,
            new_delivery: false,
        };
        let request = Request {
            id: Uuid::new_v4(),
            mutation: Mutation::Append {
                revision: &captured.revision,
                append: &append,
            },
        };
        b.apply(&request).await.expect("append preserves gap");
        let captured = a
            .capture(&source.stream_id)
            .await
            .expect("capture appended suffix");
        assert_eq!(
            captured.session.replay_gap_through,
            source.replay_gap_through
        );
        let partial_ack = Request {
            id: Uuid::new_v4(),
            mutation: Mutation::Acknowledge {
                revision: &captured.revision,
                h: last.wrapping_add(1),
                mode: SmAcknowledgementMode::PreserveResumability,
            },
        };
        assert!(matches!(
            a.apply(&partial_ack).await,
            Err(RevisionError::AcknowledgementBeyondExposure)
        ));
        let covering_ack = Request {
            id: Uuid::new_v4(),
            mutation: Mutation::Acknowledge {
                revision: &captured.revision,
                h: last.wrapping_add(2),
                mode: SmAcknowledgementMode::PreserveResumability,
            },
        };
        assert!(matches!(
            b.apply(&covering_ack).await,
            Err(RevisionError::AcknowledgementBeyondExposure)
        ));
        let captured = a
            .capture(&source.stream_id)
            .await
            .expect("gap remains without exposure proof");
        assert_eq!(
            captured.session.replay_gap_through,
            source.replay_gap_through
        );
        assert_eq!(captured.unacked.len(), 2);

        // Simulate a storage corruption after a valid commit: an internal hole
        // must make a fresh capture fail rather than mint a usable revision.
        let mut tx = db.begin_immediate().await.expect("corruption fixture");
        tx.execute(
            "DELETE FROM sm_unacked WHERE stream_id = ? AND sequence = ?",
            waddle_server::db_params![source.stream_id.as_str(), i64::from(source.outbound_count)],
        )
        .await
        .expect("remove retained suffix frame");
        tx.commit().await.expect("commit fixture corruption");
        assert!(matches!(
            b.capture(&source.stream_id).await,
            Err(RevisionError::InvalidInput)
        ));
    }

    let source = session("revision-resume-ceiling");
    let frames = vec![frame(&source.stream_id, 1)];
    let create = Request {
        id: Uuid::new_v4(),
        mutation: Mutation::Create {
            generation: Uuid::new_v4(),
            principal,
            session: &source,
            unacked: &frames,
            drained: &[],
        },
    };
    a.apply(&create)
        .await
        .expect("create resume ceiling fixture");
    let captured = b
        .capture(&source.stream_id)
        .await
        .expect("capture resume ceiling");
    let retire = Request {
        id: Uuid::new_v4(),
        mutation: Mutation::Acknowledge {
            revision: &captured.revision,
            h: 0,
            mode: SmAcknowledgementMode::RetireForPromotion,
        },
    };
    a.apply(&retire).await.expect("retire for promotion");
    let captured = b
        .capture(&source.stream_id)
        .await
        .expect("capture retired source");
    assert_eq!(captured.session.max_resume_time, Some(0));
    assert_eq!(captured.session.max_resume_duration, Duration::ZERO);
    for (resume_time, resume_duration) in [
        (Some(60), Duration::ZERO),
        (Some(0), Duration::from_secs(60)),
        (None, Duration::ZERO),
    ] {
        let mut resurrected = captured.session.clone();
        resurrected.max_resume_time = resume_time;
        resurrected.max_resume_duration = resume_duration;
        let snapshot = Request {
            id: Uuid::new_v4(),
            mutation: Mutation::Snapshot {
                revision: &captured.revision,
                session: &resurrected,
                unacked: &captured.unacked,
                drained: &[],
            },
        };
        assert!(matches!(
            a.apply(&snapshot).await,
            Err(RevisionError::InvalidInput)
        ));
        resurrected.outbound_count += 1;
        let append = PersistedDetachedAppend {
            stanza: frame(&source.stream_id, resurrected.outbound_count),
            session: resurrected,
            evicted_sequences: Vec::new(),
            ingress_append: None,
            new_delivery: false,
        };
        let append = Request {
            id: Uuid::new_v4(),
            mutation: Mutation::Append {
                revision: &captured.revision,
                append: &append,
            },
        };
        assert!(matches!(
            a.apply(&append).await,
            Err(RevisionError::InvalidInput)
        ));
    }
    let current = b
        .capture(&source.stream_id)
        .await
        .expect("retired source unchanged");
    assert_eq!(current.session.max_resume_time, Some(0));
    assert_eq!(current.session.max_resume_duration, Duration::ZERO);

    // Coverage work is proportional to supplied rows, not the counter range.
    let mut huge = session("revision-huge-window");
    huge.outbound_count = (1_u32 << 31) - 1;
    let request = Request {
        id: Uuid::new_v4(),
        mutation: Mutation::Create {
            generation: Uuid::new_v4(),
            principal,
            session: &huge,
            unacked: &[],
            drained: &[],
        },
    };
    assert!(matches!(
        a.apply(&request).await,
        Err(RevisionError::InvalidInput)
    ));
}

async fn exercise_exposure_frontier(
    a: &RevisionedSmStorage,
    b: &RevisionedSmStorage,
    db: &Database,
    principal: &AuthenticatedPrincipalRef,
) {
    for (label, last) in [("normal", 0_u32), ("wrapped", u32::MAX - 1)] {
        let mut source = session(&format!("exposure-{label}"));
        source.last_acked = last;
        source.outbound_count = last.wrapping_add(3);
        let frames = (1..=3)
            .map(|distance| frame(&source.stream_id, last.wrapping_add(distance)))
            .collect::<Vec<_>>();
        let create = Request {
            id: Uuid::new_v4(),
            mutation: Mutation::Create {
                generation: Uuid::new_v4(),
                principal,
                session: &source,
                unacked: &frames,
                drained: &[],
            },
        };
        a.apply(&create).await.expect("create exposure fixture");
        let initial = b
            .capture(&source.stream_id)
            .await
            .expect("initial frontier");
        let anchor = u64::from(last);
        assert_eq!(initial.frontier.acknowledged(), anchor);
        assert_eq!(initial.frontier.exposed(), anchor);
        assert_eq!(initial.frontier.appended(), anchor + 3);
        let premature = Request {
            id: Uuid::new_v4(),
            mutation: Mutation::Acknowledge {
                revision: &initial.revision,
                h: last.wrapping_add(1),
                mode: SmAcknowledgementMode::PreserveResumability,
            },
        };
        assert!(matches!(
            a.apply(&premature).await,
            Err(RevisionError::AcknowledgementBeyondExposure)
        ));
        let skipped = Request {
            id: Uuid::new_v4(),
            mutation: Mutation::Expose {
                revision: &initial.revision,
                ordinal: anchor + 2,
            },
        };
        assert!(matches!(
            b.apply(&skipped).await,
            Err(RevisionError::InvalidExposure)
        ));
        let first = Request {
            id: Uuid::new_v4(),
            mutation: Mutation::Expose {
                revision: &initial.revision,
                ordinal: anchor + 1,
            },
        };
        let first_result = a.apply(&first).await.expect("expose first ordinal");
        assert_eq!(
            first_result.effect,
            Effect::Exposed {
                ordinal: anchor + 1
            }
        );
        assert_eq!(
            b.readback(&first).await.expect("exposure receipt"),
            Readback::Applied(first_result.clone())
        );
        let mismatch = Request {
            id: first.id,
            mutation: Mutation::Expose {
                revision: &initial.revision,
                ordinal: anchor + 2,
            },
        };
        assert!(matches!(
            b.readback(&mismatch).await,
            Err(RevisionError::OperationIdentity)
        ));
        assert!(matches!(
            b.apply(&mismatch).await,
            Err(RevisionError::OperationIdentity)
        ));
        let exposed = b.capture(&source.stream_id).await.expect("one exposure");
        assert_eq!(exposed.frontier.exposed(), anchor + 1);
        assert_eq!(exposed.frontier.appended(), anchor + 3);

        // A replacement snapshot cannot disguise removal of the exposed frame
        // as an evicted prefix, even if the proposed suffix is otherwise valid.
        let mut missing_session = exposed.session.clone();
        missing_session.replay_gap_through = Some(last.wrapping_add(1));
        let without_exposed = exposed
            .unacked
            .iter()
            .filter(|entry| entry.sequence != last.wrapping_add(1))
            .cloned()
            .collect::<Vec<_>>();
        let missing = Request {
            id: Uuid::new_v4(),
            mutation: Mutation::Snapshot {
                revision: &exposed.revision,
                session: &missing_session,
                unacked: &without_exposed,
                drained: &[],
            },
        };
        assert!(matches!(
            a.apply(&missing).await,
            Err(RevisionError::InvalidInput)
        ));

        // Snapshot extension allocates a fourth frame without exposing it.
        let mut extended = exposed.session.clone();
        extended.outbound_count = last.wrapping_add(4);
        let mut extended_frames = exposed.unacked.clone();
        extended_frames.push(frame(&source.stream_id, extended.outbound_count));
        let snapshot = Request {
            id: Uuid::new_v4(),
            mutation: Mutation::Snapshot {
                revision: &exposed.revision,
                session: &extended,
                unacked: &extended_frames,
                drained: &[],
            },
        };
        b.apply(&snapshot).await.expect("extend snapshot");
        let stale = Request {
            id: Uuid::new_v4(),
            mutation: Mutation::Expose {
                revision: &exposed.revision,
                ordinal: anchor + 2,
            },
        };
        assert!(matches!(
            a.apply(&stale).await,
            Err(RevisionError::StaleRevision)
        ));
        let current = a
            .capture(&source.stream_id)
            .await
            .expect("extended frontier");
        assert_eq!(current.frontier.exposed(), anchor + 1);
        assert_eq!(current.frontier.appended(), anchor + 4);
        assert!(matches!(
            a.apply(&Request {
                id: Uuid::new_v4(),
                mutation: Mutation::Acknowledge {
                    revision: &current.revision,
                    h: last.wrapping_add(2),
                    mode: SmAcknowledgementMode::PreserveResumability,
                },
            })
            .await,
            Err(RevisionError::AcknowledgementBeyondExposure)
        ));
        let partial = Request {
            id: Uuid::new_v4(),
            mutation: Mutation::Acknowledge {
                revision: &current.revision,
                h: last.wrapping_add(1),
                mode: SmAcknowledgementMode::PreserveResumability,
            },
        };
        b.apply(&partial).await.expect("ACK exposed prefix");
        let current = a.capture(&source.stream_id).await.expect("partial ACK");
        assert_eq!(current.frontier.acknowledged(), anchor + 1);
        assert_eq!(current.frontier.exposed(), anchor + 1);
        assert_eq!(current.unacked.len(), 3);
        let repeated = Request {
            id: Uuid::new_v4(),
            mutation: Mutation::Expose {
                revision: &current.revision,
                ordinal: anchor + 1,
            },
        };
        assert!(matches!(
            b.apply(&repeated).await,
            Err(RevisionError::InvalidExposure)
        ));
        for ordinal in (anchor + 2)..=(anchor + 4) {
            let current = a.capture(&source.stream_id).await.expect("next capture");
            let request = Request {
                id: Uuid::new_v4(),
                mutation: Mutation::Expose {
                    revision: &current.revision,
                    ordinal,
                },
            };
            assert_eq!(
                b.apply(&request).await.expect("next exposure").effect,
                Effect::Exposed { ordinal }
            );
        }
        let current = a.capture(&source.stream_id).await.expect("full exposure");
        assert_eq!(current.frontier.exposed(), current.frontier.appended());
        let ack = Request {
            id: Uuid::new_v4(),
            mutation: Mutation::Acknowledge {
                revision: &current.revision,
                h: last.wrapping_add(4),
                mode: SmAcknowledgementMode::PreserveResumability,
            },
        };
        b.apply(&ack).await.expect("ACK full exposed prefix");
        let current = a.capture(&source.stream_id).await.expect("after full ACK");
        assert_eq!(current.frontier.acknowledged(), anchor + 4);
        assert!(current.unacked.is_empty());
        let retire = Request {
            id: Uuid::new_v4(),
            mutation: Mutation::Retire {
                revision: &current.revision,
            },
        };
        assert!(matches!(
            a.apply(&retire).await,
            Err(RevisionError::Storage(_))
        ));
        assert_eq!(
            b.readback(&first)
                .await
                .expect("historical exposure receipt"),
            Readback::Applied(first_result)
        );
    }

    let mut source = session("exposure-restart");
    source.outbound_count = 2;
    let frames = vec![frame(&source.stream_id, 1), frame(&source.stream_id, 2)];
    let create = Request {
        id: Uuid::new_v4(),
        mutation: Mutation::Create {
            generation: Uuid::new_v4(),
            principal,
            session: &source,
            unacked: &frames,
            drained: &[],
        },
    };
    a.apply(&create).await.expect("create restart fixture");
    let current = b.capture(&source.stream_id).await.expect("restart source");
    a.apply(&Request {
        id: Uuid::new_v4(),
        mutation: Mutation::Expose {
            revision: &current.revision,
            ordinal: 1,
        },
    })
    .await
    .expect("expose before restart");

    let source = session("exposure-corruption");
    let frames = vec![frame(&source.stream_id, 1)];
    a.apply(&Request {
        id: Uuid::new_v4(),
        mutation: Mutation::Create {
            generation: Uuid::new_v4(),
            principal,
            session: &source,
            unacked: &frames,
            drained: &[],
        },
    })
    .await
    .expect("create corruption fixture");
    let mut tx = db.begin_immediate().await.expect("corruption transaction");
    tx.execute(
        "UPDATE sm_revision_authority SET appended_ordinal = 2 WHERE stream_id = ?",
        waddle_server::db_params![source.stream_id.as_str()],
    )
    .await
    .expect("corrupt ordinal without violating SQL ordering checks");
    tx.commit().await.expect("commit corruption fixture");
    assert!(matches!(
        b.capture(&source.stream_id).await,
        Err(RevisionError::InvalidInput)
    ));

    let mut source = session("exposure-exhaustion");
    source.last_acked = u32::MAX - 1;
    source.outbound_count = u32::MAX;
    let frames = vec![frame(&source.stream_id, u32::MAX)];
    a.apply(&Request {
        id: Uuid::new_v4(),
        mutation: Mutation::Create {
            generation: Uuid::new_v4(),
            principal,
            session: &source,
            unacked: &frames,
            drained: &[],
        },
    })
    .await
    .expect("create exhaustion fixture");
    let mut tx = db.begin_immediate().await.expect("exhaustion transaction");
    tx.execute(
        "UPDATE sm_revision_authority SET acknowledged_ordinal = ?, exposed_ordinal = ?, appended_ordinal = ? WHERE stream_id = ?",
        waddle_server::db_params![i64::MAX - 1, i64::MAX - 1, i64::MAX, source.stream_id.as_str()],
    )
    .await
    .expect("seed consistent near-limit ordinals");
    tx.commit().await.expect("commit near-limit fixture");
    let current = b
        .capture(&source.stream_id)
        .await
        .expect("near-limit capture");
    let mut next = current.session.clone();
    next.outbound_count = 0;
    let append = PersistedDetachedAppend {
        stanza: frame(&source.stream_id, 0),
        session: next,
        evicted_sequences: Vec::new(),
        ingress_append: None,
        new_delivery: false,
    };
    assert!(matches!(
        a.apply(&Request {
            id: Uuid::new_v4(),
            mutation: Mutation::Append {
                revision: &current.revision,
                append: &append,
            },
        })
        .await,
        Err(RevisionError::OrdinalExhausted)
    ));
    let unchanged = b
        .capture(&source.stream_id)
        .await
        .expect("exhausted append rolled back");
    assert_eq!(unchanged.revision.value(), current.revision.value());
    assert_eq!(unchanged.unacked.len(), 1);
}

async fn verify_exposure_after_reopen(config: &DatabaseConfig) {
    let db = Database::from_config("reopened frontier", config)
        .await
        .expect("reopen database");
    let storage = RevisionedSmStorage::new(db);
    let stream = SmSessionId::new("exposure-restart");
    let current = storage.capture(&stream).await.expect("reopen frontier");
    assert_eq!(current.frontier.acknowledged(), 0);
    assert_eq!(current.frontier.exposed(), 1);
    assert_eq!(current.frontier.appended(), 2);
    assert!(matches!(
        storage
            .apply(&Request {
                id: Uuid::new_v4(),
                mutation: Mutation::Acknowledge {
                    revision: &current.revision,
                    h: 2,
                    mode: SmAcknowledgementMode::PreserveResumability,
                },
            })
            .await,
        Err(RevisionError::AcknowledgementBeyondExposure)
    ));
    storage
        .apply(&Request {
            id: Uuid::new_v4(),
            mutation: Mutation::Acknowledge {
                revision: &current.revision,
                h: 1,
                mode: SmAcknowledgementMode::PreserveResumability,
            },
        })
        .await
        .expect("ACK the exposed prefix after reopening");
}

async fn exercise_ack_window_collision(
    a: &RevisionedSmStorage,
    b: &RevisionedSmStorage,
    db: &Database,
    principal: &AuthenticatedPrincipalRef,
) {
    for (label, from) in [("ordinary", 0_u32), ("wrapped", u32::MAX)] {
        let mut source = session(&format!("ack-window-collision-{label}"));
        let through = from.wrapping_add(1);
        source.last_acked = from;
        source.outbound_count = through;
        let frames = vec![frame(&source.stream_id, through)];
        let create = Request {
            id: Uuid::new_v4(),
            mutation: Mutation::Create {
                generation: Uuid::new_v4(),
                principal,
                session: &source,
                unacked: &frames,
                drained: &[],
            },
        };
        a.apply(&create).await.expect("create first ACK interval");
        let captured = b.capture(&source.stream_id).await.expect("first capture");
        let expose = Request {
            id: Uuid::new_v4(),
            mutation: Mutation::Expose {
                revision: &captured.revision,
                ordinal: captured.frontier.exposed() + 1,
            },
        };
        a.apply(&expose).await.expect("expose first interval");
        let captured = b
            .capture(&source.stream_id)
            .await
            .expect("exposed first interval");
        let first_ack = Request {
            id: Uuid::new_v4(),
            mutation: Mutation::Acknowledge {
                revision: &captured.revision,
                h: through,
                mode: SmAcknowledgementMode::PreserveResumability,
            },
        };
        let first_result = a.apply(&first_ack).await.expect("first ACK window");

        // Model the same stream after one complete counter cycle, retaining
        // the old unsettled window. Subsequent append and exposure use the
        // normal candidate APIs; no billions-of-frames loop is needed.
        let later_floor = (1_u64 << 32) + u64::from(from);
        let later_floor = i64::try_from(later_floor).expect("fixture ordinal");
        let mut tx = db.begin_immediate().await.expect("seed later cycle");
        tx.execute(
            "UPDATE sm_sessions SET last_acked = ?, outbound_count = ? WHERE stream_id = ?",
            waddle_server::db_params![i64::from(from), i64::from(from), source.stream_id.as_str()],
        )
        .await
        .expect("seed wrapping counters");
        tx.execute(
            "UPDATE sm_revision_authority SET acknowledged_ordinal = ?, exposed_ordinal = ?, appended_ordinal = ? WHERE stream_id = ?",
            waddle_server::db_params![later_floor, later_floor, later_floor, source.stream_id.as_str()],
        )
        .await
        .expect("seed nonwrapping frontier");
        tx.commit().await.expect("commit later cycle");

        let current = b
            .capture(&source.stream_id)
            .await
            .expect("later-cycle capture");
        let mut appended = current.session.clone();
        appended.outbound_count = through;
        let next = frame(&source.stream_id, through);
        let custody = proof(&appended, &next);
        let append = PersistedDetachedAppend {
            session: appended,
            stanza: next,
            evicted_sequences: Vec::new(),
            ingress_append: Some(custody.clone()),
            new_delivery: false,
        };
        a.apply(&Request {
            id: Uuid::new_v4(),
            mutation: Mutation::Append {
                revision: &current.revision,
                append: &append,
            },
        })
        .await
        .expect("append later occurrence");
        let current = b.capture(&source.stream_id).await.expect("later append");
        a.apply(&Request {
            id: Uuid::new_v4(),
            mutation: Mutation::Expose {
                revision: &current.revision,
                ordinal: current.frontier.exposed() + 1,
            },
        })
        .await
        .expect("expose later occurrence");
        let before = b
            .capture(&source.stream_id)
            .await
            .expect("before colliding ACK");
        let collision = Request {
            id: Uuid::new_v4(),
            mutation: Mutation::Acknowledge {
                revision: &before.revision,
                h: through,
                mode: SmAcknowledgementMode::PreserveResumability,
            },
        };
        assert!(matches!(
            a.apply(&collision).await,
            Err(RevisionError::AcknowledgementWindowConflict)
        ));
        assert_eq!(
            b.readback(&collision)
                .await
                .expect("collision has no receipt"),
            Readback::Unconfirmed
        );
        assert_eq!(
            b.apply(&first_ack).await.expect("exact historical retry"),
            first_result
        );
        let after = a.capture(&source.stream_id).await.expect("after collision");
        assert_eq!(after.revision.value(), before.revision.value());
        assert_eq!(after.frontier, before.frontier);
        assert_eq!(after.session.last_acked, from);
        assert_eq!(after.session.outbound_count, through);
        assert_eq!(after.unacked.len(), 1);
        assert_eq!(after.unacked[0].sequence, through);
        assert_eq!(
            after.unacked[0].stanza.to_element(),
            append.stanza.stanza.to_element()
        );

        let mut rows = db.guard().await.expect("database guard").query(
            "SELECT COUNT(*) FROM sm_acknowledged_windows WHERE stream_id = ? AND from_exclusive = ? AND to_inclusive = ?",
            waddle_server::db_params![source.stream_id.as_str(), i64::from(from), i64::from(through)],
        ).await.expect("old window query");
        let row = rows
            .next()
            .await
            .expect("window result")
            .expect("window count");
        assert_eq!(row.get::<i64>(0).expect("window count"), 1);
        let mut rows = db.guard().await.expect("database guard").query(
            "SELECT disposition FROM sm_ingress_appends WHERE message_key = ? AND receipt_kind = ? AND semantic_identity_hash = ? AND resource = ?",
            waddle_server::db_params![custody.key.message_key.to_storage().to_string(), i64::from(custody.key.kind.to_storage()), custody.key.semantic_identity_hash.to_vec(), custody.key.resource.to_string()],
        ).await.expect("custody query");
        let row = rows
            .next()
            .await
            .expect("custody result")
            .expect("custody row");
        assert_eq!(row.get::<i64>(0).expect("custody disposition"), 0);

        // A duplicate h has no new settlement interval and is still allowed.
        let duplicate = Request {
            id: Uuid::new_v4(),
            mutation: Mutation::Acknowledge {
                revision: &after.revision,
                h: from,
                mode: SmAcknowledgementMode::PreserveResumability,
            },
        };
        assert_eq!(
            a.apply(&duplicate).await.expect("duplicate ACK").effect,
            Effect::Acknowledged
        );
        let duplicate_capture = b
            .capture(&source.stream_id)
            .await
            .expect("duplicate capture");
        assert_eq!(duplicate_capture.frontier, after.frontier);
        assert_eq!(duplicate_capture.unacked.len(), 1);
    }
}
