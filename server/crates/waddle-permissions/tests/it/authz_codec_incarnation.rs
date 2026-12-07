//! The startup guard that binds a SpiceDB store to the `v2_` ID codec.
//!
//! The offline tests pin the marker, its classification and the set of
//! definitions the guard requires to be empty. The `live_spicedb_` tests run
//! the production backend against a disposable SpiceDB: an empty store is
//! marked, a store holding legacy relationships or another codec's marker is
//! refused (both before the schema is rewritten), a marked
//! store is accepted, and racing replicas that write grants as soon as they
//! pass write one marker and all start.
#![cfg(feature = "test-support")]

use kameo::actor::ActorRef;
use kameo::error::SendError;
use waddle_permissions::{
    classify_codec_markers, decode_object, guarded_resource_definitions, AuthzIncarnationError,
    AuthzUserJid, CodecMarkerRow, CodecMarkerState, EnsureAuthzCodecIncarnation, EnsureSchema,
    Object, ObjectType, PermissionActor, PermissionError, Relation, Subject, SubjectType, Tuple,
    WriteTuple, AUTHZ_CODEC_MARKER_DEFINITION, AUTHZ_CODEC_MARKER_ID, AUTHZ_CODEC_MARKER_RELATION,
    AUTHZ_CODEC_VERSION, AUTHZ_ID_WIRE_PREFIX, MAX_AUTHZ_ID_BYTES,
};

use crate::spicedb_live::{LiveSpiceDb, LIVE_SPICEDB};

fn marker_row(resource_id: &str, relation: &str, subject_id: &str) -> CodecMarkerRow {
    CodecMarkerRow {
        resource_id: resource_id.to_string(),
        relation: relation.to_string(),
        subject_type: AUTHZ_CODEC_MARKER_DEFINITION.to_string(),
        subject_id: subject_id.to_string(),
        subject_relation: None,
    }
}

#[test]
fn marker_names_the_codec_version_of_the_wire_prefix() {
    assert_eq!(format!("{AUTHZ_CODEC_VERSION}_"), AUTHZ_ID_WIRE_PREFIX);
    assert_eq!(
        CodecMarkerRow::current(),
        marker_row(
            AUTHZ_CODEC_MARKER_ID,
            AUTHZ_CODEC_MARKER_RELATION,
            AUTHZ_CODEC_VERSION
        )
    );
    assert_eq!(AUTHZ_CODEC_MARKER_DEFINITION, "waddle_authz_codec");
    assert_eq!(AUTHZ_CODEC_MARKER_ID, "incarnation");
    assert_eq!(AUTHZ_CODEC_MARKER_RELATION, "codec");
    assert_eq!(AUTHZ_CODEC_VERSION, "v2");
}

#[test]
fn only_the_exact_current_marker_is_accepted() {
    let current = CodecMarkerRow::current();
    assert_eq!(classify_codec_markers(&[]), CodecMarkerState::Absent);
    assert_eq!(
        classify_codec_markers(std::slice::from_ref(&current)),
        CodecMarkerState::Current
    );

    let mut with_subject_relation = current.clone();
    with_subject_relation.subject_relation = Some(AUTHZ_CODEC_MARKER_RELATION.to_string());
    let mut other_subject_type = current.clone();
    other_subject_type.subject_type = "user".to_string();
    for rows in [
        vec![marker_row(
            AUTHZ_CODEC_MARKER_ID,
            AUTHZ_CODEC_MARKER_RELATION,
            "v3",
        )],
        vec![marker_row(
            AUTHZ_CODEC_MARKER_ID,
            AUTHZ_CODEC_MARKER_RELATION,
            "v1",
        )],
        vec![marker_row("other", AUTHZ_CODEC_MARKER_RELATION, "v2")],
        vec![with_subject_relation],
        vec![other_subject_type],
        vec![current.clone(), current.clone()],
        vec![
            current.clone(),
            marker_row(AUTHZ_CODEC_MARKER_ID, AUTHZ_CODEC_MARKER_RELATION, "v3"),
        ],
    ] {
        assert_eq!(
            classify_codec_markers(&rows),
            CodecMarkerState::Incompatible,
            "{rows:?}"
        );
    }
}

#[test]
fn guard_requires_every_waddle_definition_to_be_empty() {
    let guarded: Vec<&str> = guarded_resource_definitions().collect();
    assert!(!guarded.contains(&AUTHZ_CODEC_MARKER_DEFINITION));
    for object_type in [
        ObjectType::Server,
        ObjectType::Space,
        ObjectType::Channel,
        ObjectType::Message,
        ObjectType::Dm,
        ObjectType::Role,
    ] {
        let name = object_type.to_string();
        assert!(guarded.contains(&name.as_str()), "{name} is not guarded");
    }
    for subject_type in [
        SubjectType::User,
        SubjectType::Space,
        SubjectType::Channel,
        SubjectType::Role,
    ] {
        let name = subject_type.to_string();
        assert!(guarded.contains(&name.as_str()), "{name} is not guarded");
    }
    let mut unique = guarded.clone();
    unique.sort_unstable();
    unique.dedup();
    assert_eq!(unique.len(), guarded.len(), "{guarded:?}");
}

#[test]
fn legacy_ids_can_equal_current_wire_ids() {
    // Why an unmarked store cannot be read: the legacy substitution left IDs
    // without `@` or `.` unchanged, so a legacy channel named `v2_c2t5`
    // decodes as the current encoding of `sky`.
    assert_eq!(
        decode_object(ObjectType::Channel, "v2_c2t5").expect("valid v2 wire ID"),
        Object::new(ObjectType::Channel, "sky")
    );
}

#[test]
fn refusals_name_at_most_a_definition() {
    let error = AuthzIncarnationError::UnmarkedStoreNotEmpty {
        resource_type: "channel",
    };
    let message = PermissionError::from(error).to_string();
    assert!(message.contains("`channel`"), "{message}");
    for error in [
        AuthzIncarnationError::IncompatibleMarker,
        AuthzIncarnationError::Contended,
    ] {
        let message = PermissionError::from(error).to_string();
        assert!(!message.contains('@'), "{message}");
    }
}

#[test]
fn account_subjects_require_parser_canonical_parts() {
    let subject =
        AuthzUserJid::from_account_parts("alice", "example.org").expect("canonical account");
    assert_eq!(
        subject,
        AuthzUserJid::parse_exact("alice@example.org").expect("exact JID")
    );
    for (username, domain) in [
        ("Alice", "example.org"),
        ("alice", "Example.org"),
        ("ALICE", "EXAMPLE.ORG"),
    ] {
        assert_eq!(
            AuthzUserJid::from_account_parts(username, domain),
            Err(waddle_permissions::AuthzIdError::UserJidChangedByParser),
            "{username:?} {domain:?}"
        );
    }
    for (username, domain) in [("", "example.org"), ("a@b", "example.org"), ("a", "")] {
        assert!(
            AuthzUserJid::from_account_parts(username, domain).is_err(),
            "{username:?} {domain:?}"
        );
    }
    // The codec limit applies to the whole bare JID, not to the localpart.
    let domain = "example.org";
    let fits = "a".repeat(MAX_AUTHZ_ID_BYTES - domain.len() - 1);
    let too_long = "a".repeat(MAX_AUTHZ_ID_BYTES - domain.len());
    assert_eq!(format!("{fits}@{domain}").len(), MAX_AUTHZ_ID_BYTES);
    assert_eq!(format!("{too_long}@{domain}").len(), MAX_AUTHZ_ID_BYTES + 1);
    assert!(AuthzUserJid::from_account_parts(&fits, domain).is_ok());
    assert_eq!(
        AuthzUserJid::from_account_parts(&too_long, domain),
        Err(waddle_permissions::AuthzIdError::TooLong)
    );
}

async fn guard(actor: &ActorRef<PermissionActor>) -> Result<(), AuthzIncarnationError> {
    incarnation_outcome(actor.ask(EnsureAuthzCodecIncarnation).await)
}

async fn ensure_schema(actor: &ActorRef<PermissionActor>) -> Result<(), AuthzIncarnationError> {
    incarnation_outcome(actor.ask(EnsureSchema).await)
}

fn incarnation_outcome<M>(
    result: Result<(), SendError<M, PermissionError>>,
) -> Result<(), AuthzIncarnationError> {
    match result {
        Ok(()) => Ok(()),
        Err(SendError::HandlerError(PermissionError::AuthzIncarnation(error))) => Err(error),
        Err(other) => panic!("startup step failed outside the incarnation check: {other:?}"),
    }
}

#[tokio::test]
#[ignore = "requires a disposable SpiceDB: WADDLE_TEST_SPICEDB_ENDPOINT, WADDLE_TEST_SPICEDB_PRESHARED_KEY and WADDLE_TEST_SPICEDB_DISPOSABLE=1"]
async fn live_spicedb_marks_an_empty_store() {
    let _serial = LIVE_SPICEDB.lock().await;
    let live = LiveSpiceDb::connect_cleared().await;
    assert!(live.codec_marker_rows().await.is_empty());

    guard(&live.actor().await).await.expect("empty store");
    assert_eq!(
        live.codec_marker_rows().await,
        vec![CodecMarkerRow::current()]
    );
}

#[tokio::test]
#[ignore = "requires a disposable SpiceDB: WADDLE_TEST_SPICEDB_ENDPOINT, WADDLE_TEST_SPICEDB_PRESHARED_KEY and WADDLE_TEST_SPICEDB_DISPOSABLE=1"]
async fn live_spicedb_accepts_a_marked_store_with_relationships() {
    let _serial = LIVE_SPICEDB.lock().await;
    let live = LiveSpiceDb::connect_cleared().await;
    let first = live.actor().await;
    guard(&first).await.expect("empty store");
    first
        .ask(WriteTuple {
            tuple: Tuple::new(
                Object::new(ObjectType::Channel, "general"),
                Relation::new("member"),
                Subject::user("alice@example.org"),
            ),
        })
        .await
        .expect("grant after marking");

    // A restarted replica finds the marker and serves the existing grants.
    guard(&live.actor().await).await.expect("marked store");
    assert_eq!(
        live.codec_marker_rows().await,
        vec![CodecMarkerRow::current()]
    );
}

#[tokio::test]
#[ignore = "requires a disposable SpiceDB: WADDLE_TEST_SPICEDB_ENDPOINT, WADDLE_TEST_SPICEDB_PRESHARED_KEY and WADDLE_TEST_SPICEDB_DISPOSABLE=1"]
async fn live_spicedb_refuses_an_unmarked_store_with_legacy_rows() {
    let _serial = LIVE_SPICEDB.lock().await;
    let live = LiveSpiceDb::connect_cleared().await;
    // A ban written by the replaced encoding. Its channel ID also reads as
    // the current encoding of `sky`.
    live.write_raw(
        ("channel", "v2_c2t5"),
        "outcast",
        ("user", "alice|example=com"),
    )
    .await;

    // A restarting replica refuses before rewriting the schema, and the
    // guard refuses on its own as well.
    let replica = live.actor().await;
    let refusal = AuthzIncarnationError::UnmarkedStoreNotEmpty {
        resource_type: "channel",
    };
    assert_eq!(ensure_schema(&replica).await, Err(refusal));
    assert_eq!(guard(&replica).await, Err(refusal));
    assert!(
        live.codec_marker_rows().await.is_empty(),
        "store was marked"
    );
}

#[tokio::test]
#[ignore = "requires a disposable SpiceDB: WADDLE_TEST_SPICEDB_ENDPOINT, WADDLE_TEST_SPICEDB_PRESHARED_KEY and WADDLE_TEST_SPICEDB_DISPOSABLE=1"]
async fn live_spicedb_refuses_another_codec_version() {
    let _serial = LIVE_SPICEDB.lock().await;
    let live = LiveSpiceDb::connect_cleared().await;
    live.write_raw(
        (AUTHZ_CODEC_MARKER_DEFINITION, AUTHZ_CODEC_MARKER_ID),
        AUTHZ_CODEC_MARKER_RELATION,
        (AUTHZ_CODEC_MARKER_DEFINITION, "v3"),
    )
    .await;

    // A restarting replica refuses before rewriting that codec's schema, and
    // the guard refuses on its own as well.
    let replica = live.actor().await;
    assert_eq!(
        ensure_schema(&replica).await,
        Err(AuthzIncarnationError::IncompatibleMarker)
    );
    assert_eq!(
        guard(&replica).await,
        Err(AuthzIncarnationError::IncompatibleMarker)
    );
    assert_eq!(
        live.codec_marker_rows().await,
        vec![marker_row(
            AUTHZ_CODEC_MARKER_ID,
            AUTHZ_CODEC_MARKER_RELATION,
            "v3"
        )]
    );
}

#[tokio::test]
#[ignore = "requires a disposable SpiceDB: WADDLE_TEST_SPICEDB_ENDPOINT, WADDLE_TEST_SPICEDB_PRESHARED_KEY and WADDLE_TEST_SPICEDB_DISPOSABLE=1"]
async fn live_spicedb_racing_replicas_write_one_marker() {
    let _serial = LIVE_SPICEDB.lock().await;
    let live = LiveSpiceDb::connect_cleared().await;
    let mut replicas = Vec::new();
    for _ in 0..8 {
        replicas.push(live.actor().await);
    }

    // Each replica writes a grant as soon as its own guard passes, as the
    // startup reseed does. A replica that first read no marker can therefore
    // find another replica's grants when it scans; it must accept the store
    // once the marker is there rather than refuse it as legacy.
    let results = futures::future::join_all(replicas.iter().enumerate().map(
        |(index, replica)| async move {
            guard(replica).await?;
            replica
                .ask(WriteTuple {
                    tuple: Tuple::new(
                        Object::new(ObjectType::Server, "deployment"),
                        Relation::new("member"),
                        Subject::user(format!("replica{index}@example.org")),
                    ),
                })
                .await
                .expect("grant after the guard");
            Ok::<(), AuthzIncarnationError>(())
        },
    ))
    .await;
    assert!(results.iter().all(Result::is_ok), "{results:?}");
    assert_eq!(
        live.codec_marker_rows().await,
        vec![CodecMarkerRow::current()]
    );

    // A replica restarted afterwards sees the marker and the grants.
    guard(&live.actor().await)
        .await
        .expect("marked store with grants");
}
