//! #1585: the registry knows who in a call may publish, so viewer and
//! publisher load can be measured apart.

use std::sync::Arc;

use super::{
    captured_registration, drain_admin_tasks, fixture_config, fixture_identity,
    fixture_occupancy_session, fixture_participant_sid, observed_sids, CallId, ChronoDuration,
    Identity, LiveKitSfu, MediaCapabilities, RecordingAdmin, SessionBinding, SfuService,
};
use crate::{
    LiveParticipant, MediaAccess, MediaAccessCounts, MintGrant, SessionPublication, SfuReconciler,
};
use waddle_xmpp_core::types::Voice;

fn mint(sfu: &LiveKitSfu, call: &CallId, identity: &Identity, voice: Voice) {
    let session = SessionBinding::try_new("session").expect("session");
    sfu.issue_join_token_with_session(
        &MintGrant::unchecked(call, identity),
        MediaCapabilities::from_muc_voice(voice),
        SessionPublication {
            session: &session,
            occupant: fixture_occupancy_session(),
            expected: captured_registration(sfu, call, identity),
        },
    )
    .expect("mint")
    .expect("registered");
}

fn counts(publishers: usize, viewers: usize) -> MediaAccessCounts {
    MediaAccessCounts {
        publishers,
        viewers,
    }
}

fn live(identity: &Identity, sid: &str, media_access: Option<MediaAccess>) -> LiveParticipant {
    LiveParticipant {
        identity: identity.clone(),
        participant_sid: Some(fixture_participant_sid(sid)),
        media_generation: None,
        binding_id: None,
        jti_hash: None,
        media_access,
    }
}

#[test]
fn a_call_counts_its_viewers_apart_from_its_publishers() {
    let sfu = LiveKitSfu::try_new(fixture_config()).expect("SFU");
    let call = CallId::try_new("townhall@muc.waddle.social").expect("call");
    mint(&sfu, &call, &fixture_identity("presenter"), Voice::Voiced);
    mint(&sfu, &call, &fixture_identity("vera"), Voice::Muted);
    mint(&sfu, &call, &fixture_identity("vik"), Voice::Muted);
    // Registered without a mint here: nothing says they cannot publish, so
    // they count as the more expensive kind.
    sfu.register_call_participant(&call, &fixture_identity("restored"));

    assert_eq!(sfu.media_access_counts(&call), counts(2, 2));
    assert_eq!(sfu.participants_for_call(&call).len(), 4);
    let other = CallId::try_new("empty@muc.waddle.social").expect("call");
    assert_eq!(sfu.media_access_counts(&other), counts(0, 0));
}

#[tokio::test]
async fn a_voice_change_moves_a_participant_between_the_counts() {
    let admin = Arc::new(RecordingAdmin::default());
    let sfu = LiveKitSfu::with_admin(fixture_config(), Arc::clone(&admin) as Arc<_>);
    let call = CallId::try_new("townhall@muc.waddle.social").expect("call");
    let vera = fixture_identity("vera");
    mint(&sfu, &call, &vera, Voice::Muted);
    assert_eq!(sfu.media_access_counts(&call), counts(0, 1));

    // The SFU refuses the grant: it still holds the viewer's, and so does
    // the count.
    *admin.update_errors.lock().expect("recording lock") = true;
    sfu.update_participant_capabilities(
        &call,
        &vera,
        MediaCapabilities::from_muc_voice(Voice::Voiced),
    );
    drain_admin_tasks().await;
    assert_eq!(
        admin.call_sites.lock().expect("recording lock").as_slice(),
        [(
            crate::AdminOp::UpdateParticipant,
            crate::AdminCallSite::VoiceGrant
        )],
        "the grant was attempted"
    );
    assert_eq!(sfu.media_access_counts(&call), counts(0, 1));
    *admin.update_errors.lock().expect("recording lock") = false;

    sfu.update_participant_capabilities(
        &call,
        &vera,
        MediaCapabilities::from_muc_voice(Voice::Voiced),
    );
    drain_admin_tasks().await;
    assert_eq!(sfu.media_access_counts(&call), counts(1, 0));
    sfu.update_participant_capabilities(
        &call,
        &vera,
        MediaCapabilities::from_muc_voice(Voice::Muted),
    );
    drain_admin_tasks().await;
    assert_eq!(sfu.media_access_counts(&call), counts(0, 1));

    // A grant for someone this replica never registered adds nobody.
    sfu.update_participant_capabilities(
        &call,
        &fixture_identity("elsewhere"),
        MediaCapabilities::from_muc_voice(Voice::Muted),
    );
    drain_admin_tasks().await;
    assert_eq!(sfu.media_access_counts(&call), counts(0, 1));
}

/// Another replica minted the token and pushed the grant. This one learns
/// who may publish from the SFU's own roster at reconciliation.
#[tokio::test]
async fn a_replica_that_did_not_mint_learns_media_access_from_the_sfu() {
    let admin = Arc::new(RecordingAdmin::default());
    let sfu = LiveKitSfu::with_admin(fixture_config(), Arc::clone(&admin) as Arc<_>);
    let call = CallId::try_new("townhall@muc.waddle.social").expect("call");
    let (vera, pia, legacy) = (
        fixture_identity("vera"),
        fixture_identity("pia"),
        fixture_identity("legacy"),
    );
    for (identity, sid) in [(&vera, "PA_vera"), (&pia, "PA_pia"), (&legacy, "PA_legacy")] {
        sfu.register_call_participant_observed(
            &call,
            identity,
            &observed_sids(Some("RM_1"), Some(sid)),
        );
    }
    assert_eq!(sfu.media_access_counts(&call), counts(3, 0));

    let set_live = |roster: Vec<LiveParticipant>| {
        admin
            .live
            .lock()
            .expect("recording lock")
            .insert(call.clone(), roster);
    };
    set_live(vec![
        live(&vera, "PA_vera", Some(MediaAccess::Viewer)),
        live(&pia, "PA_pia", Some(MediaAccess::Publisher)),
        // The SFU said nothing usable about this one.
        live(&legacy, "PA_legacy", None),
    ]);
    sfu.reconcile_active_calls(ChronoDuration::seconds(3600))
        .await;
    assert_eq!(sfu.media_access_counts(&call), counts(2, 1));

    // Voice granted to vera and revoked from pia on another replica.
    set_live(vec![
        live(&vera, "PA_vera", Some(MediaAccess::Publisher)),
        live(&pia, "PA_pia", Some(MediaAccess::Viewer)),
        live(&legacy, "PA_legacy", None),
    ]);
    sfu.reconcile_active_calls(ChronoDuration::seconds(3600))
        .await;
    assert_eq!(sfu.media_access_counts(&call), counts(2, 1));
    set_live(vec![
        live(&vera, "PA_vera", Some(MediaAccess::Publisher)),
        live(&pia, "PA_pia", Some(MediaAccess::Publisher)),
        live(&legacy, "PA_legacy", None),
    ]);
    sfu.reconcile_active_calls(ChronoDuration::seconds(3600))
        .await;
    assert_eq!(sfu.media_access_counts(&call), counts(3, 0));
}
