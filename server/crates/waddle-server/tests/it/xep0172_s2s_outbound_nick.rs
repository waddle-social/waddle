//! XEP-0172 across S2S, outbound: the available presence a local account
//! sends to a room on a remote domain names the account by its
//! identity-provider display name, as the presence a local room reflects
//! does, so the remote room's occupants (and the clients behind them) show
//! the account by name. The server vouches for the name whatever the
//! client put in the stanza, and an account with no name carries none.
//!
//! The deployment's remote route is a stand-in that records every stanza it
//! is offered and accepts it, over the production `/ws` router on a
//! loopback socket.
#![cfg(feature = "test-support")]

// The shared loopback fixture serves several suites; this one does not
// write catalog rows.
#[allow(dead_code)]
#[path = "ws_loopback_support/mod.rs"]
mod ws_loopback_support;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use minidom::Element;
use waddle_server::destination::{RemoteOutbound, RemoteRoute, RemoteRouteOutcome};
use waddle_server::test_support::websocket_state;
use waddle_ws_test_support::iq::send_stanza;
use waddle_ws_test_support::WsXmppClient;
use waddle_xmpp::muc::presence::NS_MUC;
use waddle_xmpp::xep::NS_NICK;
use waddle_xmpp::Stanza;
use ws_loopback_support::Loopback;
use xmpp_parsers::presence::{Presence, Show, Type as PresenceType};

const OCCUPANT: &str = "room@muc.remote.test/alice";
const WAIT: Duration = Duration::from_secs(10);

/// A remote route that records every presence it is offered and accepts it.
#[derive(Default)]
struct RecordingRoute {
    presences: Mutex<Vec<Presence>>,
}

impl RecordingRoute {
    fn offered(&self) -> Vec<Presence> {
        match self.presences.lock() {
            Ok(presences) => presences.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        }
    }

    async fn presence_with(&self, show: Option<Show>) -> Presence {
        let deadline = tokio::time::Instant::now() + WAIT;
        loop {
            if let Some(found) = self
                .offered()
                .into_iter()
                .find(|presence| presence.show == show && presence.to.is_some())
            {
                return found;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "the route was offered no such presence"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

#[async_trait]
impl RemoteRoute for RecordingRoute {
    async fn route(&self, outbound: RemoteOutbound) -> RemoteRouteOutcome {
        if let Stanza::Presence(presence) = outbound.stanza() {
            let mut presences = match self.presences.lock() {
                Ok(presences) => presences,
                Err(poisoned) => poisoned.into_inner(),
            };
            presences.push(presence.clone());
        }
        RemoteRouteOutcome::Accepted
    }
}

async fn alice(route: Arc<RecordingRoute>) -> (Loopback, WsXmppClient) {
    let mut state = websocket_state().await;
    let route: Arc<dyn RemoteRoute> = route;
    Arc::get_mut(&mut state)
        .expect("an unshared test state")
        .deps
        .remote_route = route;
    let loopback = Loopback::serve(state).await;
    loopback.account("alice").await;
    let client = loopback.client("alice", "phone").await;
    (loopback, client)
}

fn nicks(presence: &Presence) -> Vec<String> {
    presence
        .payloads
        .iter()
        .filter(|payload| payload.is("nick", NS_NICK))
        .map(Element::text)
        .collect()
}

fn available(show: Option<Show>, with_muc: bool, client_nick: Option<&str>) -> Presence {
    let mut presence = Presence::new(PresenceType::None);
    presence.to = Some(OCCUPANT.parse().expect("occupant JID"));
    presence.show = show;
    if with_muc {
        presence
            .payloads
            .push(Element::builder("x", NS_MUC).build());
    }
    if let Some(client_nick) = client_nick {
        presence.payloads.push(
            Element::builder("nick", NS_NICK)
                .append(client_nick)
                .build(),
        );
    }
    presence
}

#[tokio::test]
async fn a_join_and_an_update_for_a_remote_room_carry_the_accounts_display_name() {
    let route = Arc::new(RecordingRoute::default());
    let (loopback, mut client) = alice(route.clone()).await;
    loopback.state.deps.app_state.account_display_names.record(
        &"alice@example.com".parse().expect("bare JID"),
        Some("Alice Liddell"),
    );

    // The client's own claim is replaced by the name the server vouches for.
    send_stanza(&mut client, available(None, true, Some("Queen of Hearts"))).await;
    let join = route.presence_with(None).await;
    assert_eq!(nicks(&join), ["Alice Liddell"], "{join:?}");

    send_stanza(&mut client, available(Some(Show::Away), false, None)).await;
    let update = route.presence_with(Some(Show::Away)).await;
    assert_eq!(nicks(&update), ["Alice Liddell"], "{update:?}");
}

#[tokio::test]
async fn an_account_without_a_display_name_sends_no_nick_to_a_remote_room() {
    let route = Arc::new(RecordingRoute::default());
    let (loopback, mut client) = alice(route.clone()).await;
    loopback
        .state
        .deps
        .app_state
        .account_display_names
        .record(&"alice@example.com".parse().expect("bare JID"), None);

    send_stanza(&mut client, available(None, true, Some("Queen of Hearts"))).await;
    let join = route.presence_with(None).await;
    assert!(nicks(&join).is_empty(), "{join:?}");
}
