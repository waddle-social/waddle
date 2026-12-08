//! The synchronous twins of the ingress admission and the stream-management
//! stream steps leave the same outcomes and the same rows as their awaited
//! functions, on separate fresh databases, including every refusal.
#![cfg(feature = "test-support")]

use jid::BareJid;
use uuid::Uuid;
use waddle_extensions::PluginId;
use waddle_server::ingress::{
    ExtensionPrincipal, IngressPrincipal, IngressStreamIdentity, IngressSubmission,
    RemoteIngressTarget, RemoteOccupantPrincipal,
};
use waddle_server::permissions::host_grant::{
    PrincipalPolicy, ServedAccountDomains, StreamEvidence,
};
use waddle_server::test_support::ingress_twins::{
    enable_room_observers_for_test, write_view_for_test, Step,
};
use waddle_xmpp::auth::{
    AuthContextId, AuthContextVersion, AuthenticatedPrincipalRef, ExtensionGrantId,
    ExtensionGrantRef, ExtensionGrantScope, PrincipalAuthEpoch,
};
use waddle_xmpp::identity::CanonicalDomain;
use waddle_xmpp::ingress::{NormalizedTarget, SmIngressId, TransportGeneration, WireHandledCount};
use waddle_xmpp::pending_delivery::SmSessionId;

use crate::ingress_support::IngressFixture;
use crate::ingress_twins::{digest, envelope, equivalent, key, nothing};

fn sql(statement: &str) -> Step {
    Step::Sql {
        sql: statement.to_owned(),
    }
}

fn admit(fixture: &IngressFixture, edit: impl FnOnce(&mut IngressSubmission)) -> Vec<Step> {
    let mut submission = fixture.submission(None, "hello");
    edit(&mut submission);
    vec![Step::AssertAdmission {
        submission: Box::new(submission),
    }]
}

fn refused(outcome: Result<Vec<String>, String>, expected: &str) {
    let error = outcome.expect_err("the admission is refused");
    assert!(error.contains(expected), "{error}");
}

fn jid(raw: &str) -> BareJid {
    raw.parse().expect("bare JID")
}

#[tokio::test]
async fn a_session_principal_is_admitted_until_its_session_expires() {
    let session = |expires: &'static str| {
        move |_: &IngressFixture| vec![sql(&format!("UPDATE sessions SET expires_at = {expires}"))]
    };
    equivalent(|f| admit(f, |_| {}), nothing)
        .await
        .expect("a session without an expiry");
    equivalent(|f| admit(f, |_| {}), session("'2999-01-01T00:00:00+00:00'"))
        .await
        .expect("a session that has not expired");
    refused(
        equivalent(|f| admit(f, |_| {}), session("'2000-01-01T00:00:00+00:00'")).await,
        "PrincipalAssertionFailed",
    );
    refused(
        equivalent(|f| admit(f, |_| {}), session("'not a time'")).await,
        "InvalidStoredPrincipalExpiry",
    );
}

#[tokio::test]
async fn a_session_principal_without_a_matching_session_or_identity_is_refused() {
    let other_epoch = |f: &IngressFixture| {
        AuthenticatedPrincipalRef::new(
            f.principal.bare_jid().clone(),
            AuthContextId::new(f.principal.auth_context_id().as_uuid()),
            AuthContextVersion::new(3),
            PrincipalAuthEpoch::new(6),
        )
    };
    refused(
        equivalent(
            |f| {
                let stale = other_epoch(f);
                admit(f, move |submission| {
                    submission.principal = IngressPrincipal::Authenticated(stale.clone());
                    submission.identity = IngressStreamIdentity::Ephemeral { principal: stale };
                })
            },
            nothing,
        )
        .await,
        "PrincipalAssertionFailed",
    );
    refused(
        equivalent(
            |f| {
                let stale = other_epoch(f);
                admit(f, move |submission| {
                    submission.identity = IngressStreamIdentity::Ephemeral { principal: stale };
                })
            },
            nothing,
        )
        .await,
        "PrincipalAssertionFailed",
    );
    refused(
        equivalent(
            |f| {
                admit(f, |submission| {
                    submission.identity = IngressStreamIdentity::Extension {
                        plugin: PluginId::try_new("plugin-a".to_owned()).expect("plugin"),
                        requester: None,
                    };
                })
            },
            nothing,
        )
        .await,
        "PrincipalAssertionFailed",
    );
}

const GRANT: u128 = 0xa1;

fn plugin() -> PluginId {
    PluginId::try_new("plugin-a".to_owned()).expect("plugin")
}

fn grant(scope: ExtensionGrantScope) -> ExtensionGrantRef {
    ExtensionGrantRef {
        grant_id: ExtensionGrantId::new(Uuid::from_u128(GRANT)),
        plugin: plugin(),
        scope,
    }
}

fn insert_grant(scope: i64, room: &str) -> Step {
    let room = if scope == 1 {
        format!("'{room}'")
    } else {
        "NULL".to_owned()
    };
    sql(&format!(
        "INSERT INTO extension_grants (grant_id, tenant_id, plugin_id, scope, room_jid, granted_at) VALUES ('{}', 'example.com', 'plugin-a', {scope}, {room}, 'now')",
        Uuid::from_u128(GRANT)
    ))
}

fn extension(
    fixture: &IngressFixture,
    scope: ExtensionGrantScope,
    requester: Option<&str>,
    target: Option<&str>,
) -> Vec<Step> {
    let requester = requester.map(jid);
    let target = target.map(|room| NormalizedTarget::Bare(jid(room)));
    admit(fixture, move |submission| {
        submission.principal = IngressPrincipal::Extension(ExtensionPrincipal {
            grant: grant(scope),
            requester: requester.clone(),
            sender: jid("romeo@example.com"),
        });
        submission.identity = IngressStreamIdentity::Extension {
            plugin: plugin(),
            requester,
        };
        submission.connection_generation = TransportGeneration::Host;
        if let Some(target) = target {
            submission.target = target;
        }
    })
}

#[tokio::test]
async fn an_extension_grant_is_asserted_against_its_durable_row() {
    let send = |_: &IngressFixture| vec![insert_grant(0, "")];
    equivalent(
        |f| {
            extension(
                f,
                ExtensionGrantScope::Send,
                Some("romeo@example.com"),
                None,
            )
        },
        send,
    )
    .await
    .expect("a live grant and an existing requester");
    equivalent(
        |f| extension(f, ExtensionGrantScope::Send, None, None),
        send,
    )
    .await
    .expect("a grant without a requester");

    let room = "room@rooms.example.com";
    let provider = |_: &IngressFixture| vec![insert_grant(1, room)];
    equivalent(
        |f| {
            extension(
                f,
                ExtensionGrantScope::ProviderRoom(jid(room)),
                None,
                Some(room),
            )
        },
        provider,
    )
    .await
    .expect("a provider-room grant addressed to its room");
    refused(
        equivalent(
            |f| {
                extension(
                    f,
                    ExtensionGrantScope::ProviderRoom(jid(room)),
                    None,
                    Some("other@rooms.example.com"),
                )
            },
            provider,
        )
        .await,
        "PrincipalAssertionFailed",
    );
}

#[tokio::test]
async fn an_extension_grant_that_is_missing_revoked_or_different_is_refused() {
    refused(
        equivalent(
            |f| extension(f, ExtensionGrantScope::Send, None, None),
            nothing,
        )
        .await,
        "Missing",
    );
    refused(
        equivalent(
            |f| extension(f, ExtensionGrantScope::Send, None, None),
            |_| {
                vec![
                    insert_grant(0, ""),
                    sql("UPDATE extension_grants SET revoked_at = 'then'"),
                ]
            },
        )
        .await,
        "Revoked",
    );
    let room = "room@rooms.example.com";
    refused(
        equivalent(
            |f| {
                extension(
                    f,
                    ExtensionGrantScope::ProviderRoom(jid(room)),
                    None,
                    Some(room),
                )
            },
            |_| vec![insert_grant(0, "")],
        )
        .await,
        "Mismatch",
    );
    let wrong_plugin = |f: &IngressFixture| {
        admit(f, |submission| {
            submission.principal = IngressPrincipal::Extension(ExtensionPrincipal {
                grant: grant(ExtensionGrantScope::Send),
                requester: None,
                sender: jid("romeo@example.com"),
            });
            submission.identity = IngressStreamIdentity::Extension {
                plugin: PluginId::try_new("plugin-b".to_owned()).expect("plugin"),
                requester: None,
            };
            submission.connection_generation = TransportGeneration::Host;
        })
    };
    refused(
        equivalent(wrong_plugin, |_| vec![insert_grant(0, "")]).await,
        "PrincipalAssertionFailed",
    );
}

#[tokio::test]
async fn an_extension_requester_must_still_be_an_account() {
    let send = |_: &IngressFixture| vec![insert_grant(0, "")];
    refused(
        equivalent(
            |f| {
                extension(
                    f,
                    ExtensionGrantScope::Send,
                    Some("ghost@example.com"),
                    None,
                )
            },
            send,
        )
        .await,
        "RequesterGone",
    );
    equivalent(
        |f| extension(f, ExtensionGrantScope::Send, Some("native@example.com"), None),
        |_| {
            vec![
                insert_grant(0, ""),
                sql("INSERT INTO native_users (username, domain, password_hash, salt, stored_key, server_key, jid_key) VALUES ('native', 'example.com', 'h', 's', x'00', x'00', 'native@example.com')"),
            ]
        },
    )
    .await
    .expect("a native account is an account");
}

fn remote_room(fixture: &IngressFixture) -> Vec<Step> {
    admit(fixture, |submission| {
        let account = jid("guest@rawkode.chat");
        submission.sender = "guest@rawkode.chat/web".parse().expect("sender");
        submission.principal = IngressPrincipal::Remote(RemoteOccupantPrincipal {
            account: account.clone(),
            evidence: StreamEvidence::co_hosted(),
        });
        submission.identity = IngressStreamIdentity::Remote {
            account,
            target: RemoteIngressTarget::Room,
        };
        submission.target = NormalizedTarget::Bare(jid("room@rooms.example.com"));
        submission.connection_generation = TransportGeneration::Host;
    })
}

fn domain(raw: &str) -> CanonicalDomain {
    CanonicalDomain::parse_canonical(raw).expect("canonical domain")
}

fn remote_direct(
    fixture: &IngressFixture,
    sender_home: &str,
    recipient: &str,
    co_hosted: bool,
) -> Vec<Step> {
    let policy = PrincipalPolicy::new(ServedAccountDomains::new([domain("example.com")]), None);
    let policy = if co_hosted {
        policy.with_co_hosted([domain("rawkode.chat")])
    } else {
        policy
    };
    let account = jid(&format!("guest@{sender_home}"));
    let recipient = jid(recipient);
    admit(fixture, move |submission| {
        submission.sender = format!("{account}/web").parse().expect("sender");
        submission.principal = IngressPrincipal::Remote(RemoteOccupantPrincipal {
            account: account.clone(),
            evidence: StreamEvidence::co_hosted(),
        });
        submission.identity = IngressStreamIdentity::Remote {
            account,
            target: RemoteIngressTarget::Account {
                admission: Box::new(policy),
            },
        };
        submission.target = NormalizedTarget::Bare(recipient);
        submission.connection_generation = TransportGeneration::Host;
    })
}

#[tokio::test]
async fn a_remote_occupant_of_a_room_is_admitted_while_no_host_grant_store_is_attached() {
    equivalent(remote_room, nothing)
        .await
        .expect("no attachment means the room keeps its own checks");
}

#[tokio::test]
async fn a_remote_direct_message_is_admitted_for_an_account_that_is_held_and_not_retired() {
    equivalent(
        |f| remote_direct(f, "rawkode.chat", "romeo@example.com", true),
        nothing,
    )
    .await
    .expect("a recipient with an account row");
    let native = |_: &IngressFixture| {
        vec![sql("INSERT INTO native_users (username, domain, password_hash, salt, stored_key, server_key, jid_key) VALUES ('native', 'example.com', 'h', 's', x'00', x'00', 'native@example.com')")]
    };
    equivalent(
        |f| remote_direct(f, "rawkode.chat", "native@example.com", true),
        native,
    )
    .await
    .expect("a native account is an account");

    for (home, recipient, co_hosted) in [
        ("rawkode.chat", "nobody@example.com", true),
        ("rawkode.chat", "romeo@other.test", true),
        ("rawkode.chat", "rawkode.chat", true),
        ("rawkode.chat", "guest@rawkode.chat", true),
        ("unadmitted.test", "romeo@example.com", true),
        ("rawkode.chat", "romeo@example.com", false),
    ] {
        refused(
            equivalent(|f| remote_direct(f, home, recipient, co_hosted), nothing).await,
            "PrincipalAssertionFailed",
        );
    }

    let retired = waddle_db::retirement::retirement_key_of(&jid("romeo@example.com"))
        .expect("a retirement key");
    refused(
        equivalent(
            |f| remote_direct(f, "rawkode.chat", "romeo@example.com", true),
            |_| {
                vec![sql(&format!(
                    "INSERT INTO retired_account_jids (jid_key, localpart_key, retired_at_ms) VALUES ('{retired}', 'romeo', 1)"
                ))]
            },
        )
        .await,
        "PrincipalAssertionFailed",
    );
}

#[tokio::test]
async fn a_closure_reads_the_host_grant_gate_and_the_observers_flag_of_its_unit_of_work() {
    let fixture = IngressFixture::sqlite().await;
    assert_eq!(
        write_view_for_test(&fixture.uow).await.expect("view"),
        (false, false)
    );
    enable_room_observers_for_test(&fixture.uow);
    assert_eq!(
        write_view_for_test(&fixture.uow).await.expect("view"),
        (false, true),
        "the flag is read from the unit of work when the closure runs"
    );
    fixture.close().await;
}

const STREAM: &str = "stream-1";

fn stream_id(n: u128) -> SmIngressId {
    SmIngressId::from_storage(Uuid::from_u128(n))
}

fn lock(sm_ingress_id: u128, wire: u32, checkpoint: u32) -> Step {
    Step::LockStream {
        identity: IngressStreamIdentity::Resumable {
            stream_id: SmSessionId::new(STREAM.to_owned()),
            sm_ingress_id: stream_id(sm_ingress_id),
            reserved_wire_position: WireHandledCount::from_storage(wire),
            checkpoint_h: WireHandledCount::from_storage(checkpoint),
        },
    }
}

fn finish(message: u128) -> Step {
    Step::FinishStream { key: key(message) }
}

fn messages(count: u128) -> impl Fn(&IngressFixture) -> Vec<Step> {
    move |f| {
        (1..=count)
            .map(|n| Step::RecordMessage {
                key: key(n),
                digest: digest(f, &format!("o{n}"), &format!("m{n}")),
                envelope: Some(envelope(f, &format!("m{n}"))),
            })
            .collect()
    }
}

#[tokio::test]
async fn a_stream_is_minted_locked_and_advanced_one_ordinal_at_a_time() {
    let outcome = equivalent(
        |_| {
            vec![
                lock(77, 1, 1),
                finish(1),
                lock(77, 2, 2),
                finish(2),
                lock(77, 2, 2),
                finish(2),
            ]
        },
        messages(2),
    )
    .await
    .expect("committed");
    assert!(outcome[0].contains("ordinal"), "{outcome:?}");
    assert!(outcome[4].contains("bound: Some"), "{outcome:?}");

    let none = equivalent(
        |f| {
            vec![
                Step::LockStream {
                    identity: IngressStreamIdentity::Ephemeral {
                        principal: f.principal.clone(),
                    },
                },
                finish(1),
            ]
        },
        nothing,
    )
    .await
    .expect("a stream-less identity locks nothing");
    assert_eq!(none[0], "None");
}

#[tokio::test]
async fn the_wire_generation_follows_the_checkpoint_across_a_counter_wrap() {
    let positions = [0x4000_0000, 0x8000_0000, 0xC000_0000, u32::MAX, 0];
    equivalent(
        |_| {
            let mut steps = Vec::new();
            for (n, position) in positions.into_iter().enumerate() {
                steps.extend([lock(77, position, position), finish(n as u128 + 1)]);
            }
            steps.extend([lock(77, u32::MAX, 0), finish(4), lock(77, 3, 3), finish(6)]);
            steps
        },
        messages(6),
    )
    .await
    .expect("a wrap advances the generation and a replay of the old one is found");
}

#[tokio::test]
async fn a_stream_step_that_conflicts_with_stored_state_is_refused() {
    refused(
        equivalent(
            |_| vec![lock(78, 1, 1)],
            |f| {
                let mut steps = messages(1)(f);
                steps.extend([lock(77, 1, 1), finish(1)]);
                steps
            },
        )
        .await,
        "InvalidStoredSmIngressId",
    );
    refused(
        equivalent(|_| vec![lock(77, 1, 1), finish(9)], messages(1)).await,
        "EffectIntentMessageMissing",
    );
    refused(
        equivalent(
            |_| vec![lock(77, 51, 51), finish(2)],
            |f| {
                let mut steps = messages(2)(f);
                steps.extend([
                    lock(77, 50, 50),
                    finish(1),
                    sql("UPDATE ingress_sm_streams SET handled_ordinal = '0'"),
                ]);
                steps
            },
        )
        .await,
        "SmOrdinalConflict",
    );
}

#[tokio::test]
async fn a_frontier_that_moved_is_idempotent_or_stale() {
    let setup = |f: &IngressFixture| {
        let mut steps = messages(3)(f);
        steps.extend([lock(77, 1, 1), finish(1), lock(77, 2, 2), finish(2)]);
        steps
    };
    equivalent(
        |_| {
            vec![
                lock(77, 3, 3),
                sql("UPDATE ingress_sm_streams SET handled_ordinal = '9'"),
                finish(3),
            ]
        },
        setup,
    )
    .await
    .expect("a frontier already past the ordinal is idempotent");
    refused(
        equivalent(
            |_| {
                vec![
                    lock(77, 3, 3),
                    sql("UPDATE ingress_sm_streams SET handled_ordinal = '0'"),
                    finish(3),
                ]
            },
            setup,
        )
        .await,
        "IngressFrontierStale",
    );
}
