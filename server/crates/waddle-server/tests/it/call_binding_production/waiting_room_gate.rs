//! The waiting-room gate as seen over authenticated XMPP.

use minidom::Element;
use waddle_xmpp::xep::xep_waddle_call_admission::NS_CALL_ADMISSION;

use super::participant_notices::{assert_no_notice, full_jid, join_call, join_call_response};
use super::visitor_room_calls::{condition, owner, token, Visit, ROOM};

pub(super) fn assert_held(frames: &[String], knock: bool) {
    assert!(token(frames).is_none(), "held account received a token");
    let refusal: Element = frames.last().expect("refusal").parse().expect("stanza");
    assert_refusal(&refusal, knock);
}

fn assert_refusal(refusal: &Element, knock: bool) {
    assert_eq!(condition(refusal), Some("forbidden"), "{refusal:?}");
    assert_eq!(
        refusal
            .children()
            .find(|child| child.name() == "error")
            .is_some_and(|error| error.has_child("knock-required", NS_CALL_ADMISSION)),
        knock,
        "{refusal:?}",
    );
}

#[tokio::test]
async fn an_outsider_is_held_while_the_call_is_live() {
    let visit = Visit::start(&owner(true, true)).await;
    let mut host = visit.fixture.creator().await;
    join_call(&mut host, "host").await;
    let mut bob = visit.visitor("bob").await;
    bob.join(ROOM, "bob").await;

    let before = visit.provider_counts();
    assert_held(&join_call_response(&mut bob.0, "visitor").await, true);
    assert_eq!(visit.provider_counts(), before, "no SFU preparation");
    assert!(!visit.in_call(&full_jid(&bob.0)));
    assert_no_notice(&mut bob.0).await;
}

#[tokio::test]
async fn an_outsider_cannot_start_a_call() {
    let visit = Visit::start(&owner(true, true)).await;
    let mut host = visit.fixture.creator().await;
    let mut bob = visit.visitor("bob").await;
    bob.join(ROOM, "bob").await;

    let before = visit.provider_counts();
    for sid in ["attempt", "retry"] {
        assert_held(&join_call_response(&mut bob.0, sid).await, false);
    }
    assert_eq!(visit.provider_counts(), before, "no SFU preparation");
    for count in [
        "SELECT count(*) FROM call_sfu_bindings",
        "SELECT count(*) FROM audit_records WHERE kind='call'",
    ] {
        let mut rows = visit
            .fixture
            .database
            .guard()
            .await
            .expect("tenant database")
            .query(count, ())
            .await
            .expect(count);
        let left: i64 = rows.next_row().expect("count row").get(0).expect("count");
        assert_eq!(left, 0, "{count}");
    }
    assert!(!visit.in_call(&full_jid(&bob.0)));
    super::participant_notices::assert_room_archive_empty(&mut host).await;
}

#[tokio::test]
async fn a_held_marker_is_neither_reflected_nor_read_as_a_leave() {
    use std::time::Duration;

    use waddle_xmpp::xep::xep0167::MediaKind;
    use waddle_xmpp::xep::xep0272::Muji;

    use super::visitor_room_calls::{bobs_presence, contents, marker, publish};

    let visit = Visit::start(&owner(true, true)).await;
    let mut host = crate::co_hosted_tenant_federation::Client(visit.fixture.creator().await);
    let mut bob = visit.visitor("bob").await;
    bob.join(ROOM, "bob").await;
    bobs_presence(&mut host).await;

    for payload in [Muji::preparing(), contents(&[MediaKind::Audio])] {
        publish(&mut bob, Some(payload.to_element())).await;
        let refused = bobs_presence(&mut bob).await;
        assert_eq!(refused.attr("type"), Some("error"), "{refused:?}");
        assert_refusal(&refused, false);
    }
    assert!(
        host.receives(Duration::from_millis(200), |stanza| {
            stanza.name() == "presence"
                && stanza.attr("from") == Some("notices@muc.example.com/bob@other.example")
        })
        .await
        .is_none(),
        "refused marker was broadcast"
    );
    super::participant_notices::assert_room_archive_empty(&mut host.0).await;

    publish(&mut bob, None).await;
    let cleared = bobs_presence(&mut bob).await;
    assert_eq!(cleared.attr("type"), None);
    assert_eq!(marker(&cleared), None);

    join_call(&mut host.0, "host").await;
    publish(&mut bob, Some(Muji::preparing().to_element())).await;
    let refused = bobs_presence(&mut bob).await;
    assert_eq!(refused.attr("type"), Some("error"));
    assert_refusal(&refused, true);
}

#[tokio::test]
async fn an_admitted_account_keeps_its_place_after_a_raise() {
    use super::host_mute::completion_note;
    use super::host_mute::waiting_room::{offer, submit};
    use super::visitor_room_calls::{bobs_presence, marker, publish, HOME};
    use crate::co_hosted_tenant_federation::Client;
    use waddle_xmpp::xep::xep0272::Muji;

    let visit = Visit::start(&owner(true, true)).await;
    let mut host = visit.fixture.creator_with_waiting_room_off().await;
    join_call(&mut host, "host").await;
    let mut bob = visit.visitor("bob").await;
    bob.join(ROOM, "bob").await;
    join_call(&mut bob.0, "before-raise").await;

    let form = offer(&mut host).await;
    completion_note(submit(&mut host, form, "everyone").await);

    let mut phone = Client(visit.fixture.authenticated_at(HOME, "bob").await);
    phone.0.bind("phone").await.expect("phone resource");
    phone.join(ROOM, "bob").await;
    publish(&mut phone, Some(Muji::preparing().to_element())).await;
    let echo = bobs_presence(&mut phone).await;
    assert_eq!(echo.attr("type"), None);
    assert_eq!(marker(&echo), Some(Muji::preparing()));
    assert!(token(&join_call_response(&mut phone.0, "second-device").await).is_some());
}

#[tokio::test]
async fn the_sfu_ejects_an_outsider_who_was_never_admitted() {
    use waddle_sfu::Identity;

    let visit = Visit::start(&owner(true, true)).await;
    let mut host = visit.fixture.creator().await;
    join_call(&mut host, "host").await;
    let mut bob = visit.visitor("bob").await;
    bob.join(ROOM, "bob").await;
    let device = full_jid(&bob.0);

    assert_eq!(
        reported_without_admission(&visit, &device).await,
        [Identity::from_jid(device)]
    );
}

#[tokio::test]
async fn the_room_level_distinguishes_each_standing() {
    use waddle_ws_test_support::iq::round_trip;
    use waddle_xmpp::muc::admin::{build_admin_items_query, AdminItem};
    use waddle_xmpp::Affiliation;
    use xmpp_parsers::iq::Iq;

    use super::participant_notices::{join_room, room, set_room_level};
    use super::viewer_admission::moderate;

    for (level, admitted) in [
        ("off", [true, true, true, true]),
        ("outsiders", [true, true, true, false]),
        ("everyone", [true, false, false, false]),
    ] {
        let visit = Visit::start(&owner(true, true)).await;
        let mut host = visit.fixture.creator().await;
        moderate(&mut host).await;
        set_room_level(&mut host, &room(), level).await;

        let mut own = visit.fixture.client("local").await;
        join_room(&mut own, "local").await;
        let mut lasting = visit.visitor("member").await;
        let grant = round_trip(
            &mut host,
            Iq::Set {
                from: None,
                to: Some(room().into()),
                id: "grant-member".to_owned(),
                payload: build_admin_items_query(&[AdminItem {
                    jid: Some("member@other.example".parse().expect("visitor")),
                    nick: None,
                    affiliation: Some(Affiliation::Member),
                    role: None,
                    reason: None,
                }]),
            },
        )
        .await;
        assert!(matches!(grant, Iq::Result { .. }), "{grant:?}");
        lasting.join(ROOM, "member").await;
        let mut outsider = visit.visitor("bob").await;
        outsider.join(ROOM, "bob").await;

        for ((client, sid), allowed) in [
            (&mut host, "moderator"),
            (&mut own, "own-tenant"),
            (&mut lasting.0, "lasting-role"),
            (&mut outsider.0, "outsider"),
        ]
        .into_iter()
        .zip(admitted)
        {
            let frames = join_call_response(client, sid).await;
            if allowed {
                let issued = token(&frames)
                    .unwrap_or_else(|| panic!("{level}/{sid}: expected token: {frames:?}"));
                if sid == "outsider" {
                    assert!(issued.subscribe_only(), "a voiceless visitor can listen");
                }
            } else {
                assert_held(&frames, true);
            }
        }
    }
}

#[tokio::test]
async fn room_call_levels_do_not_gate_a_direct_call() {
    use std::time::Duration;

    use waddle_xmpp::xep::xep0166::NS_JINGLE;
    use waddle_xmpp::xep::xep_waddle_livekit_transport::NS_WADDLE_LIVEKIT_TRANSPORT;
    use xmpp_parsers::jingle::Action;

    use super::jingle_iq;
    use super::participant_notices::{join_room, room, set_room_level};

    let visit = Visit::start(&owner(true, true)).await;
    let mut host = visit.fixture.creator().await;
    set_room_level(&mut host, &room(), "everyone").await;
    let mut bob = visit.fixture.client("bob").await;
    let mut carol = visit.fixture.client("carol").await;
    join_room(&mut bob, "bob").await;
    join_room(&mut carol, "carol").await;
    let request = jingle_iq(
        &full_jid(&bob),
        full_jid(&carol).into(),
        "direct",
        Action::SessionInitiate,
        None,
    );
    bob.send(&String::from(&Element::from(request)))
        .await
        .expect("send the direct call request");
    let forwarded = carol
        .recv_matching_within(Duration::from_secs(10), |frame| {
            frame.parse::<Element>().is_ok_and(|stanza| {
                stanza.get_child("jingle", NS_JINGLE).is_some_and(|jingle| {
                    jingle.attr("action") == Some("session-initiate")
                        && jingle.children().any(|content| {
                            content.has_child("transport", NS_WADDLE_LIVEKIT_TRANSPORT)
                        })
                })
            })
        })
        .await;
    assert!(forwarded.is_ok(), "{forwarded:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_raise_during_media_preparation_wins_before_publication() {
    use std::sync::mpsc;
    use std::time::Duration;

    use super::host_mute::completion_note;
    use super::host_mute::waiting_room::{offer, submit};

    let visit = Visit::start(&owner(true, true)).await;
    let mut host = visit.fixture.creator_with_waiting_room_off().await;
    join_call(&mut host, "host").await;
    let mut bob = visit.visitor("bob").await;
    bob.join(ROOM, "bob").await;
    let form = offer(&mut host).await;
    let (started, probing) = tokio::sync::oneshot::channel();
    let (release, released) = mpsc::channel();
    visit.on_next_occupancy_probe(move || {
        started.send(()).expect("wait for media preparation");
        released
            .recv_timeout(Duration::from_secs(15))
            .expect("raise applied");
    });
    let raise = async {
        probing.await.expect("media preparation started");
        completion_note(submit(&mut host, form, "everyone").await);
        release.send(()).expect("continue media preparation");
    };
    let (frames, ()) = tokio::join!(join_call_response(&mut bob.0, "racing"), raise);
    assert_held(&frames, true);
    assert!(!visit.in_call(&full_jid(&bob.0)));
}

#[tokio::test]
async fn only_moderators_enter_a_room_call_without_a_catalog_row() {
    let visit = Visit::start(&owner(true, true)).await;
    let mut host = visit.fixture.creator().await;
    let mut local = visit.fixture.client("local").await;
    super::participant_notices::join_room(&mut local, "local").await;
    // Reproduce a persisted room from before catalog registration was required.
    visit
        .fixture
        .database
        .guard()
        .await
        .expect("tenant writer")
        .execute("DELETE FROM channels WHERE id = 'notices'", ())
        .await
        .expect("simulate a missing catalog row");

    join_call(&mut host, "host").await;
    assert_held(&join_call_response(&mut local, "local").await, false);
}

#[tokio::test]
async fn a_reload_and_unlock_keep_the_accounts_waiting_room_admission() {
    use std::sync::Arc;

    use waddle_server::test_support::livekit_application_router;
    use waddle_xmpp::admin::{NS_CALL_LOCK, NS_CALL_UNLOCK};

    use super::host_mute::completion_note;
    use super::host_mute::waiting_room::{offer, submit};
    use super::visitor_room_calls::{leaves, lose, report, HOME};
    use crate::co_hosted_tenant_federation::Client;
    use crate::xep0050_call_mute_all_ws::set_lock;

    let visit = Visit::start(&owner(true, true)).await;
    let mut host = visit.fixture.creator_with_waiting_room_off().await;
    join_call(&mut host, "host").await;
    let mut bob = visit.visitor("bob").await;
    bob.join(ROOM, "bob").await;
    let admitted = token(&join_call(&mut bob.0, "initial").await).expect("visitor token");
    let form = offer(&mut host).await;
    completion_note(submit(&mut host, form, "everyone").await);

    let device = full_jid(&bob.0);
    let app = livekit_application_router(Arc::clone(&visit.fixture.state));
    report(&app, "participant_joined", &device, admitted.attributes()).await;
    report(&app, "participant_left", &device, admitted.attributes()).await;
    leaves(&visit, &device).await;
    lose(&visit, bob).await;
    let mut bob = Client(visit.fixture.authenticated_at(HOME, "bob").await);
    bob.0.bind("web").await.expect("rebind web resource");
    bob.join(ROOM, "bob").await;

    completion_note(set_lock(&mut host, NS_CALL_LOCK).await);
    let locked = join_call_response(&mut bob.0, "locked").await;
    assert_held(&locked, false);
    assert!(locked
        .last()
        .expect("forbidden IQ")
        .contains("locked this call"));

    completion_note(set_lock(&mut host, NS_CALL_UNLOCK).await);
    join_call(&mut bob.0, "reload").await;
}

#[tokio::test]
async fn removal_takes_precedence_over_waiting_room_admission() {
    use super::host_mute::completion_note;
    use super::host_mute::removal::{select_bob, send};
    use super::host_mute::waiting_room::{offer, submit};
    use super::participant_notices::join_room;
    use waddle_sfu::{CallId, Identity, LiveParticipant, ParticipantSid};

    let visit = Visit::start(&owner(true, true)).await;
    let mut host = visit.fixture.creator().await;
    let binding = token(&join_call(&mut host, "host").await)
        .expect("host token")
        .binding_id();
    let mut bob = visit.fixture.client("bob").await;
    join_room(&mut bob, "bob").await;
    join_call(&mut bob, "before-raise").await;
    let form = offer(&mut host).await;
    completion_note(submit(&mut host, form, "everyone").await);

    visit.set_reported_room(
        &CallId::try_new(ROOM).expect("call"),
        "RM_remove",
        vec![LiveParticipant {
            identity: Identity::from_jid(full_jid(&bob)),
            participant_sid: Some(ParticipantSid::try_new("PA_bob").expect("participant SID")),
            media_generation: None,
            binding_id: Some(binding),
            jti_hash: None,
            media_access: None,
        }],
    );
    let remove = select_bob(&mut host).await;
    completion_note(send(&mut host, remove).await);
    let refused = join_call_response(&mut bob, "after-removal").await;
    assert_held(&refused, false);
    assert!(refused
        .last()
        .expect("forbidden IQ")
        .contains("removed you"));
}

#[tokio::test]
async fn a_raised_level_keeps_the_marker_of_someone_already_in_the_call() {
    use waddle_xmpp::xep::xep0272::Muji;

    use super::host_mute::completion_note;
    use super::host_mute::waiting_room::{offer, submit};
    use super::visitor_room_calls::{bobs_presence, marker, publish};

    let visit = Visit::start(&owner(true, true)).await;
    let mut host = visit.fixture.creator_with_waiting_room_off().await;
    join_call(&mut host, "host").await;
    let mut bob = visit.visitor("bob").await;
    bob.join(ROOM, "bob").await;
    join_call(&mut bob.0, "before-raise").await;
    let form = offer(&mut host).await;
    completion_note(submit(&mut host, form, "everyone").await);

    publish(&mut bob, Some(Muji::preparing().to_element())).await;
    let echo = bobs_presence(&mut bob).await;
    assert_eq!(echo.attr("type"), None);
    assert!(marker(&echo).is_some_and(|marker| marker.preparing));
    assert!(visit.in_call(&full_jid(&bob.0)));
}

#[tokio::test]
async fn a_new_call_holds_an_account_admitted_to_its_predecessor() {
    use std::time::Duration;

    use minidom::rxml::xml_ncname;
    use waddle_server::call_binding::BindingEndReason;
    use waddle_xmpp::ns::JABBER_CLIENT;
    use waddle_xmpp::xep::xep0167::MediaKind;
    use waddle_xmpp::xep::xep0272::NS_MUJI;
    use xmpp_parsers::iq::Iq;

    use super::participant_notices::{room, set_room_level};
    use super::visitor_room_calls::{contents, hang_up};
    use crate::co_hosted_tenant_federation::Client;

    let visit = Visit::start(&owner(true, true)).await;
    let mut host = Client(visit.fixture.creator_with_waiting_room_off().await);
    join_call(&mut host.0, "first").await;
    let first = visit.binding().await;
    let mut bob = visit.visitor("bob").await;
    bob.join(ROOM, "bob").await;
    join_call(&mut bob.0, "before-end").await;

    for (client, sid) in [(&mut bob, "before-end"), (&mut host, "first")] {
        assert!(matches!(
            hang_up(client, sid, None).await,
            Iq::Result { .. }
        ));
    }
    visit
        .fixture
        .manager
        .end_confirmed(&first, BindingEndReason::Completed)
        .await
        .expect("the provider confirmed the old call ended");
    set_room_level(&mut host.0, &room(), "outsiders").await;

    let presence = Element::builder("presence", JABBER_CLIENT)
        .attr(
            xml_ncname!("to").to_owned(),
            "notices@muc.example.com/alice",
        )
        .append(contents(&[MediaKind::Audio]).to_element())
        .build();
    host.0
        .send(&String::from(&presence))
        .await
        .expect("advertise the next call");
    host.0
        .recv_matching_within(Duration::from_secs(10), |frame| {
            frame.parse::<Element>().is_ok_and(|stanza| {
                stanza.name() == "presence"
                    && stanza.attr("from") == Some("notices@muc.example.com/alice")
                    && stanza.has_child("muji", NS_MUJI)
            })
        })
        .await
        .expect("the host's marker was accepted");

    let next = token(&join_call(&mut host.0, "next").await)
        .expect("host token")
        .binding_id();
    assert_ne!(next, first.id);
    assert_held(&join_call_response(&mut bob.0, "after-end").await, true);
}

#[tokio::test]
async fn an_own_tenant_member_cannot_start_a_call_at_everyone() {
    use super::participant_notices::{join_room, room, set_room_level};

    let visit = Visit::start(&owner(true, true)).await;
    let mut host = visit.fixture.creator().await;
    set_room_level(&mut host, &room(), "everyone").await;
    let mut local = visit.fixture.client("local").await;
    join_room(&mut local, "local").await;

    assert_held(&join_call_response(&mut local, "start").await, false);
}

#[tokio::test]
async fn a_locked_call_tells_a_held_person_that_it_is_locked() {
    use waddle_xmpp::admin::NS_CALL_LOCK;
    use waddle_xmpp::xep::xep0272::Muji;

    use super::host_mute::completion_note;
    use super::visitor_room_calls::{bobs_presence, publish};
    use crate::xep0050_call_mute_all_ws::set_lock;

    let visit = Visit::start(&owner(true, true)).await;
    let mut host = visit.fixture.creator().await;
    join_call(&mut host, "host").await;
    let mut bob = visit.visitor("bob").await;
    bob.join(ROOM, "bob").await;
    completion_note(set_lock(&mut host, NS_CALL_LOCK).await);

    let request = join_call_response(&mut bob.0, "locked").await;
    assert_held(&request, false);
    let text = "A moderator locked this call. You can join when it is unlocked.";
    assert!(request.last().expect("refusal").contains(text));

    publish(&mut bob, Some(Muji::preparing().to_element())).await;
    let marker = bobs_presence(&mut bob).await;
    assert_refusal(&marker, false);
    assert!(String::from(&marker).contains(text), "{marker:?}");
}

/// The SFU reports `device` in the call, which its account was issued no
/// credential for. Returns the identities taken out of the call.
async fn reported_without_admission(
    visit: &Visit,
    device: &jid::FullJid,
) -> Vec<waddle_sfu::Identity> {
    use std::sync::Arc;

    use waddle_server::test_support::{drain_bound_call_teardown_at, livekit_application_router};
    use waddle_server::time::now_ms;
    use waddle_sfu::{CallId, Identity, LiveParticipant, ParticipantAttributes, ParticipantSid};

    use super::visitor_room_calls::report;

    let call = CallId::try_new(ROOM).expect("room call");
    let binding = visit.binding().await.id;
    visit.set_reported_room(
        &call,
        "RM_visit",
        vec![LiveParticipant {
            identity: Identity::from_jid(device.clone()),
            participant_sid: Some(ParticipantSid::try_new("PA_visit").expect("participant SID")),
            media_generation: None,
            binding_id: Some(binding),
            jti_hash: None,
            media_access: None,
        }],
    );
    visit.fixture.state.deps.app_state.node_lifecycle.serve();
    let app = livekit_application_router(Arc::clone(&visit.fixture.state));
    report(
        &app,
        "participant_joined",
        device,
        &ParticipantAttributes {
            binding_id: Some(binding),
            ..ParticipantAttributes::default()
        },
    )
    .await;
    let outbox = visit
        .fixture
        .manager
        .binding_outbox(&call)
        .expect("teardown");
    drain_bound_call_teardown_at(&visit.fixture.state, &outbox, now_ms())
        .await
        .expect("deliver removals");
    visit.removed_from_sfu()
}

#[tokio::test]
async fn an_sfu_report_leaves_people_the_level_does_not_hold_alone() {
    use super::participant_notices::join_room;

    let visit = Visit::start(&owner(true, true)).await;
    let mut host = visit.fixture.creator().await;
    join_call(&mut host, "host").await;
    let mut local = visit.fixture.client("local").await;
    join_room(&mut local, "local").await;

    assert_eq!(
        reported_without_admission(&visit, &full_jid(&local)).await,
        []
    );
}

#[tokio::test]
async fn an_sfu_report_leaves_another_device_of_an_admitted_account_alone() {
    use super::host_mute::completion_note;
    use super::host_mute::waiting_room::{offer, submit};
    use super::visitor_room_calls::HOME;
    use crate::co_hosted_tenant_federation::Client;

    let visit = Visit::start(&owner(true, true)).await;
    let mut host = visit.fixture.creator_with_waiting_room_off().await;
    join_call(&mut host, "host").await;
    let mut bob = visit.visitor("bob").await;
    bob.join(ROOM, "bob").await;
    join_call(&mut bob.0, "admitted").await;
    let form = offer(&mut host).await;
    completion_note(submit(&mut host, form, "everyone").await);
    let mut phone = Client(visit.fixture.authenticated_at(HOME, "bob").await);
    phone.0.bind("phone").await.expect("phone resource");
    phone.join(ROOM, "bob").await;

    assert_eq!(
        reported_without_admission(&visit, &full_jid(&phone.0)).await,
        []
    );
}
