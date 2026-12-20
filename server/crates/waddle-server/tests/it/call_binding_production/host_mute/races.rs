//! Role changes, binding replacement, and publication races on the mute path.

use std::sync::atomic::Ordering;
use std::time::Duration;

use jid::Jid;
use waddle_server::call_binding::BindingEndReason;
use waddle_server::test_support::drain_terminal_muji_at_admission;
use waddle_ws_test_support::iq::round_trip;
use waddle_ws_test_support::WsXmppClient;
use waddle_xmpp::muc::admin::{build_admin_items_query, AdminItem};
use waddle_xmpp::xep::xep0050::{Note, NS_COMMANDS};
use waddle_xmpp_core::disco::items::DISCO_ITEMS_NS;
use waddle_xmpp_core::types::Role;
use xmpp_parsers::iq::Iq;
use xmpp_parsers::stanza_error::DefinedCondition;

use super::super::participant_notices::{
    assert_no_notice, full_jid, join_room, receive_body, room,
};
use super::{completion_note, live_mute_fixture, mic, mute_records, publisher};
use crate::xep0050_call_mute_all_ws::{assert_error, discover, execute};

pub(in crate::call_binding_production) async fn set_role(
    client: &mut WsXmppClient,
    nick: &str,
    role: Role,
) {
    let result = round_trip(
        client,
        Iq::Set {
            from: None,
            to: Some(Jid::from(room())),
            id: "set-room-role".to_owned(),
            payload: build_admin_items_query(&[AdminItem {
                jid: None,
                nick: Some(nick.to_owned()),
                affiliation: None,
                role: Some(role),
                reason: None,
            }]),
        },
    )
    .await;
    assert!(matches!(result, Iq::Result { .. }), "{result:?}");
}

#[tokio::test]
async fn a_demoted_moderator_cannot_mute_or_audit() {
    let (fixture, mut owner, admin, binding) = live_mute_fixture().await;
    let mut moderator = fixture.client("moderator").await;
    let mut participant = fixture.client("participant").await;
    join_room(&mut moderator, "moderator").await;
    join_room(&mut participant, "participant").await;
    set_role(&mut owner, "moderator", Role::Moderator).await;
    let target = Jid::from(room());
    assert!(matches!(
        discover(
            &mut moderator,
            target.clone(),
            DISCO_ITEMS_NS,
            Some(NS_COMMANDS)
        )
        .await,
        Iq::Result { .. }
    ));
    set_role(&mut owner, "moderator", Role::Participant).await;
    *admin.inventory.lock().expect("publications") = vec![publisher(
        &full_jid(&participant),
        Some(binding.id),
        vec![mic("TR_audio")],
    )];

    assert_error(
        execute(&mut moderator, target).await,
        DefinedCondition::Forbidden,
    );

    assert_eq!(admin.inventory_reads.load(Ordering::Relaxed), 0);
    assert!(admin.muted.lock().expect("mute RPCs").is_empty());
    assert!(mute_records(&fixture.database, &binding.call_id)
        .await
        .is_empty());
}

#[tokio::test]
async fn replacing_the_binding_after_the_snapshot_refuses_the_command() {
    let (fixture, mut host, admin, binding) = live_mute_fixture().await;
    let mut participant = fixture.client("participant").await;
    join_room(&mut participant, "participant").await;
    let jid = full_jid(&participant);
    *admin.inventory.lock().expect("publications") =
        vec![publisher(&jid, Some(binding.id), vec![mic("TR_old")])];
    let pause = admin.pause_next_snapshot();
    let replace = async {
        pause.captured.notified().await;
        assert!(fixture
            .manager
            .end_confirmed(&binding, BindingEndReason::Completed)
            .await
            .expect("end incumbent"));
        drain_terminal_muji_at_admission(&fixture.state, &binding.call_id)
            .await
            .expect("finish incumbent room cleanup");
        let successor = fixture
            .manager
            .admit(&binding.call_id, true)
            .await
            .expect("bind successor");
        assert_ne!(successor.id, binding.id);
        *admin.inventory.lock().expect("publications") = vec![publisher(
            &jid,
            Some(successor.id),
            vec![mic("TR_successor")],
        )];
        pause.resume.notify_one();
        successor
    };
    let (reply, successor) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(execute(&mut host, Jid::from(room())), replace)
    })
    .await
    .expect("replace the call during listing");
    assert_error(reply, DefinedCondition::ItemNotFound);
    assert!(admin.muted.lock().expect("mute RPCs").is_empty());
    assert!(mute_records(&fixture.database, &binding.call_id)
        .await
        .is_empty());
    assert_eq!(
        fixture
            .manager
            .resolve_existing(&binding.call_id)
            .await
            .expect("resolve call")
            .expect("successor")
            .id,
        successor.id,
    );
    assert_no_notice(&mut participant).await;
}

#[tokio::test]
async fn mute_uses_the_snapshot_and_skips_a_track_removed_by_voice_revocation() {
    let (fixture, mut host, admin, binding) = live_mute_fixture().await;
    let mut participant = fixture.client("participant").await;
    let mut revoked = fixture.client("revoked").await;
    let mut control = fixture.resource("alice", "control").await;
    join_room(&mut control, "alice").await;
    let mut late = fixture.client("late").await;
    join_room(&mut participant, "participant").await;
    join_room(&mut revoked, "revoked").await;
    let jid = full_jid(&participant);
    let revoked_jid = full_jid(&revoked);
    *admin.inventory.lock().expect("publications") = vec![
        publisher(&jid, Some(binding.id), vec![mic("TR_audio")]),
        publisher(&revoked_jid, Some(binding.id), vec![mic("TR_revoked")]),
    ];
    let pause = admin.pause_next_snapshot();
    let change_publications = async {
        pause.captured.notified().await;
        set_role(&mut control, "revoked", Role::Visitor).await;
        join_room(&mut late, "late").await;
        *admin.inventory.lock().expect("publications") = vec![
            publisher(&jid, Some(binding.id), vec![mic("TR_audio")]),
            publisher(
                &full_jid(&late),
                Some(binding.id),
                vec![mic("TR_late_audio")],
            ),
        ];
        pause.resume.notify_one();
    };
    let (reply, ()) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(execute(&mut host, Jid::from(room())), change_publications)
    })
    .await
    .expect("change publications during listing");

    assert_eq!(completion_note(reply), Note::info("Muted 1 audio tracks."));
    assert_eq!(admin.inventory_reads.load(Ordering::Relaxed), 1);
    let mut muted = admin.muted.lock().expect("mute RPCs").clone();
    muted.sort();
    let mut expected = vec![
        (jid, "TR_audio".to_owned()),
        (revoked_jid, "TR_revoked".to_owned()),
    ];
    expected.sort();
    assert_eq!(muted, expected);
    receive_body(&mut participant, "alice muted your audio.").await;
    assert_no_notice(&mut revoked).await;
    assert_no_notice(&mut late).await;
}
