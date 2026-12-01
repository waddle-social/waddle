//! XEP-0280 Message Carbons integration over the WebSocket transport.
//!
//! This covers the app-facing `waddle-server` WebSocket path, which is
//! the only supported XMPP C2S transport.

use waddle_ws_test_support as ws_common;

use ws_common::{TestServer, WsXmppClient};

const DOMAIN: &str = "localhost";
const USERNAME: &str = "admin";

async fn enable_carbons(client: &mut WsXmppClient, id: &str) -> Result<(), String> {
    client
        .send(&format!(
            r#"<iq xmlns="jabber:client" type="set" id="{id}"><enable xmlns="urn:xmpp:carbons:2"/></iq>"#
        ))
        .await?;
    let _ = client.recv_matching(|frame| frame.contains(id)).await?;
    Ok(())
}

async fn enable_resumption(client: &mut WsXmppClient) -> Result<String, String> {
    client
        .send(r#"<enable xmlns="urn:xmpp:sm:3" resume="true"/>"#)
        .await?;
    let enabled = client
        .recv_matching(|frame| frame.contains("<enabled"))
        .await?;
    attr_value(&enabled, "id").ok_or_else(|| format!("enabled missing id: {enabled}"))
}

fn attr_value(frame: &str, attr: &str) -> Option<String> {
    let double = format!("{attr}=\"");
    if let Some(start) = frame.find(&double).map(|start| start + double.len()) {
        let end = frame[start..].find('"')?;
        return Some(frame[start..start + end].to_string());
    }
    let single = format!("{attr}='");
    let start = frame.find(&single).map(|start| start + single.len())?;
    let end = frame[start..].find('\'')?;
    Some(frame[start..start + end].to_string())
}

#[tokio::test]
async fn sent_carbon_delivered_to_opted_in_sibling_over_websocket() {
    let server = TestServer::start();
    let password = server.fixed_account_password().to_string();

    let mut desktop = WsXmppClient::connect_and_auth(
        &server.ws_url(),
        DOMAIN,
        USERNAME,
        &password,
        &format!("desktop-{}", uuid::Uuid::new_v4()),
    )
    .await
    .expect("desktop connection");
    enable_carbons(&mut desktop, "carbons-enable-desktop")
        .await
        .expect("enable carbons");

    let mut phone = WsXmppClient::connect_and_auth(
        &server.ws_url(),
        DOMAIN,
        USERNAME,
        &password,
        &format!("phone-{}", uuid::Uuid::new_v4()),
    )
    .await
    .expect("phone connection");

    phone
        .send(
            r#"<message xmlns="jabber:client" to="ghost@localhost" type="chat" id="ws-carbon-1"><body>websocket sent carbon proof</body></message>"#,
        )
        .await
        .expect("send dm");

    let carbon = desktop
        .recv_matching(|frame| {
            frame.contains("urn:xmpp:carbons:2")
                && frame.contains("<sent")
                && frame.contains("websocket sent carbon proof")
        })
        .await
        .expect("desktop receives sent carbon");

    assert!(
        carbon.contains("urn:xmpp:carbons:2"),
        "expected carbon namespace in frame: {carbon}"
    );

    let _ = phone.close().await;
    let _ = desktop.close().await;
}

async fn connect_sibling_pair(server: &TestServer) -> (WsXmppClient, WsXmppClient) {
    let password = server.fixed_account_password().to_string();
    let mut desktop = WsXmppClient::connect_and_auth(
        &server.ws_url(),
        DOMAIN,
        USERNAME,
        &password,
        &format!("desktop-{}", uuid::Uuid::new_v4()),
    )
    .await
    .expect("desktop connection");
    enable_carbons(&mut desktop, "carbons-enable-desktop")
        .await
        .expect("enable carbons");
    let phone = WsXmppClient::connect_and_auth(
        &server.ws_url(),
        DOMAIN,
        USERNAME,
        &password,
        &format!("phone-{}", uuid::Uuid::new_v4()),
    )
    .await
    .expect("phone connection");
    (desktop, phone)
}

/// XEP-0280 §6.1: "A MESSAGE containing a XEP-0249 SHOULD be
/// carbon-copied." Rules `urn:xmpp:carbons:rules:0` make this REQUIRED.
#[tokio::test]
async fn bodyless_direct_invitation_is_sent_carbon_copied() {
    let server = TestServer::start();
    let (mut desktop, mut phone) = connect_sibling_pair(&server).await;

    phone
        .send(
            r#"<message xmlns="jabber:client" to="ghost@localhost" id="inv-direct-1"><x xmlns="jabber:x:conference" jid="room@conference.localhost"/></message>"#,
        )
        .await
        .expect("send direct invitation");

    let carbon = desktop
        .recv_matching(|frame| {
            frame.contains("urn:xmpp:carbons:2")
                && frame.contains("<sent")
                && frame.contains("jabber:x:conference")
        })
        .await
        .expect("desktop receives sent carbon for direct invitation");
    assert!(carbon.contains("room@conference.localhost"), "{carbon}");

    let _ = phone.close().await;
    let _ = desktop.close().await;
}

/// XEP-0280 §6.1: "A MESSAGE containing a Mediated Invitation SHOULD be
/// carbon-copied."
#[tokio::test]
async fn bodyless_mediated_invitation_is_sent_carbon_copied() {
    let server = TestServer::start();
    let (mut desktop, mut phone) = connect_sibling_pair(&server).await;

    phone
        .send(
            r#"<message xmlns="jabber:client" to="ghost@localhost" id="inv-mediated-1"><x xmlns="http://jabber.org/protocol/muc#user"><invite to="ghost@localhost"/></x></message>"#,
        )
        .await
        .expect("send mediated invitation");

    desktop
        .recv_matching(|frame| {
            frame.contains("urn:xmpp:carbons:2")
                && frame.contains("<sent")
                && frame.contains("muc#user")
        })
        .await
        .expect("desktop receives sent carbon for mediated invitation");

    let _ = phone.close().await;
    let _ = desktop.close().await;
}

#[tokio::test]
async fn sent_carbon_replays_to_detached_resumable_sibling() {
    let server = TestServer::start();
    let password = server.fixed_account_password().to_string();
    let desktop_resource = format!("desktop-detached-{}", uuid::Uuid::new_v4());

    let mut desktop = WsXmppClient::connect_and_auth(
        &server.ws_url(),
        DOMAIN,
        USERNAME,
        &password,
        &desktop_resource,
    )
    .await
    .expect("desktop connection");
    enable_carbons(&mut desktop, "carbons-enable-detached")
        .await
        .expect("enable carbons");
    let stream_id = enable_resumption(&mut desktop)
        .await
        .expect("enable resumption");
    drop(desktop);

    let mut phone = WsXmppClient::connect_and_auth(
        &server.ws_url(),
        DOMAIN,
        USERNAME,
        &password,
        &format!("phone-{}", uuid::Uuid::new_v4()),
    )
    .await
    .expect("phone connection");
    let mut resumed = None;
    let mut replay = None;
    for attempt in 0..20 {
        let body = format!("detached carbon proof {attempt}");
        phone
            .send(&format!(
                r#"<message xmlns="jabber:client" to="ghost@localhost" type="chat" id="ws-carbon-detached-{attempt}"><body>{body}</body></message>"#
            ))
            .await
            .expect("send dm");

        let mut candidate = WsXmppClient::connect(&server.ws_url())
            .await
            .expect("resume connection");
        candidate
            .authenticate(DOMAIN, USERNAME, &password)
            .await
            .expect("authenticate resume connection");
        candidate
            .send(&format!(
                r#"<resume xmlns="urn:xmpp:sm:3" previd="{stream_id}" h="0"/>"#
            ))
            .await
            .expect("send resume");
        match tokio::time::timeout(
            std::time::Duration::from_millis(500),
            candidate.recv_matching(|frame| frame.contains(&body)),
        )
        .await
        {
            Ok(Ok(frame)) => {
                replay = Some(frame);
                resumed = Some(candidate);
                break;
            }
            _ => {
                drop(candidate);
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
        }
    }
    let replay = replay.expect("detached carbon replay");
    assert!(
        replay.contains("urn:xmpp:carbons:2") && replay.contains("<sent"),
        "expected sent carbon replay: {replay}"
    );

    let _ = phone.close().await;
    if let Some(resumed) = resumed {
        let _ = resumed.close().await;
    }
}

#[path = "ingress_support.rs"]
pub mod ingress_support;

async fn frozen_carbon_destinations_retry(fixture: ingress_support::IngressFixture) {
    use kameo::actor::Spawn;
    use std::time::Duration;
    use waddle_server::ingress::commit::commit_submission;
    use waddle_server::ingress::effects::delivery::ExternalDeliveryEffect;
    use waddle_server::ingress::effects::Effect;
    use waddle_server::ingress::execute::{execute_effects, terminalize_if_complete};
    use waddle_server::ingress::{
        Deps, ExternalEffect, ExternalOutcome, ImmediateSink, PlannedEffect,
    };
    use waddle_xmpp::ingress::IngressEffectIntent;
    use waddle_xmpp::protocol::CarbonKind;
    use waddle_xmpp::registry::{ConnectionRegistry, RegisterUserResource, UserRegistryActor};
    use waddle_xmpp::Stanza;

    let registry = ConnectionRegistry::new();
    let users = UserRegistryActor::spawn(UserRegistryActor::new());
    let mut submission = fixture.submission(Some("xep0280-partial-carbon"), "carbon fanout");
    let source = submission.sender.clone();
    let owner = source.to_bare();
    let first = owner.with_resource_str("a-first").expect("first");
    let middle = owner.with_resource_str("b-middle").expect("middle");
    let last = owner.with_resource_str("c-last").expect("last");
    let (first_tx, mut first_rx) = tokio::sync::mpsc::channel(8);
    let (middle_tx, middle_rx) = tokio::sync::mpsc::channel(8);
    let (last_tx, mut last_rx) = tokio::sync::mpsc::channel(8);
    registry.register_with_carbons(first.clone(), first_tx, true);
    registry.register_with_carbons(middle.clone(), middle_tx, true);
    registry.register_with_carbons(last.clone(), last_tx, true);
    for recipient in [&first, &middle, &last] {
        users
            .ask(RegisterUserResource {
                jid: recipient.clone(),
                entry: registry
                    .entry(recipient)
                    .expect("registered carbon resource"),
            })
            .await
            .expect("register carbon actor resource");
        submission.plan.intents.push(IngressEffectIntent::Carbons {
            carbon_recipients: vec![recipient.clone()],
            excluded_source: source.clone(),
            kind: CarbonKind::Sent,
        });
        submission
            .plan
            .plan
            .push(PlannedEffect::new(Effect::External(
                ExternalEffect::Delivery(ExternalDeliveryEffect::Carbons {
                    owner: owner.clone(),
                    recipient: recipient.clone(),
                    exclude: vec![source.clone()],
                    message: Box::new(submission.plan.sanitized_message.clone()),
                    kind: CarbonKind::Sent,
                }),
            )));
    }
    let decision = commit_submission(&fixture.uow, &submission, 1)
        .await
        .expect("commit carbons");
    drop(middle_rx);
    let mut deps = Deps::new(&registry, "example.com");
    deps.user_registry = Some(&users);
    let report = execute_effects(
        &fixture.uow,
        &fixture.db,
        &decision,
        &ImmediateSink,
        &deps,
        Duration::from_secs(5),
    )
    .await;
    assert_eq!(
        report
            .outcomes
            .iter()
            .filter(|(_, outcome)| *outcome == ExternalOutcome::Done)
            .count(),
        2
    );
    assert_eq!(
        report
            .outcomes
            .iter()
            .filter(|(_, outcome)| *outcome == ExternalOutcome::Failed)
            .count(),
        1
    );
    assert!(report.receipt_failures.is_empty());
    let key = decision.message_key.expect("canonical key");
    assert!(!terminalize_if_complete(
        &fixture.uow,
        key,
        waddle_xmpp::telemetry::attributes::IngressEffectExecutionPhase::Live
    )
    .await
    .expect("partial receipts"));
    for (recipient, receiver) in [(first, &mut first_rx), (last, &mut last_rx)] {
        let delivered = receiver.try_recv().expect("healthy carbon destination");
        let obligation = delivered
            .ingress_append
            .as_ref()
            .expect("frozen carbon append identity");
        assert_eq!(obligation.key.message_key, key);
        assert_eq!(obligation.key.resource, recipient);
        assert_eq!(obligation.sender_bare, source.to_bare());
        assert_eq!(
            obligation.key.kind.to_storage(),
            waddle_xmpp::ingress::IngressEffectKind::Carbons.storage_tag()
        );
        assert!(
            obligation.received_at.is_some(),
            "recovery retains original receipt time"
        );
        let Stanza::Message(copy) = delivered.stanza else {
            panic!("carbon must be a message")
        };
        assert_eq!(copy.from, Some(owner.clone().into()));
        assert_eq!(copy.to, Some(recipient.into()));
        assert!(copy
            .payloads
            .iter()
            .any(|payload| xmpp_parsers::carbons::Sent::try_from(payload.clone()).is_ok()));
    }
    let (retry_tx, mut retry_rx) = tokio::sync::mpsc::channel(8);
    registry.register_with_carbons(middle.clone(), retry_tx, true);
    users
        .ask(RegisterUserResource {
            jid: middle.clone(),
            entry: registry
                .entry(&middle)
                .expect("reconnected carbon resource"),
        })
        .await
        .expect("register reconnected carbon actor resource");
    let retry = commit_submission(&fixture.uow, &submission, 1)
        .await
        .expect("retry carbons");
    let report = execute_effects(
        &fixture.uow,
        &fixture.db,
        &retry,
        &ImmediateSink,
        &deps,
        Duration::from_secs(5),
    )
    .await;
    assert!(report
        .outcomes
        .iter()
        .all(|(_, outcome)| *outcome == ExternalOutcome::Done));
    assert!(report.receipt_failures.is_empty());
    assert!(retry_rx.try_recv().is_ok());
    assert!(
        first_rx.try_recv().is_err(),
        "confirmed first destination is not repeated"
    );
    assert!(
        last_rx.try_recv().is_err(),
        "confirmed last destination is not repeated"
    );
    assert!(terminalize_if_complete(
        &fixture.uow,
        key,
        waddle_xmpp::telemetry::attributes::IngressEffectExecutionPhase::Live
    )
    .await
    .expect("complete receipts"));
    fixture.close().await;
}

#[tokio::test]
async fn sqlite_xep0280_closed_resource_preserves_destinations_and_retries_missing_only() {
    frozen_carbon_destinations_retry(ingress_support::IngressFixture::sqlite().await).await;
}

#[tokio::test]
async fn postgres_xep0280_closed_resource_preserves_destinations_and_retries_missing_only() {
    if let Some(fixture) = ingress_support::IngressFixture::postgres("xep0280_partial_carbon").await
    {
        frozen_carbon_destinations_retry(fixture).await;
    }
}
