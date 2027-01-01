//! The waiting room of a room call, for somebody it holds: knock, see where
//! the knock stands, and stop waiting (`server/docs/specs/call-admission.md`).
//! Moderators answer through the room's call commands.

use chrono::SecondsFormat;
use jid::{BareJid, Jid};
use minidom::Element;
use waddle_xmpp_client::call_admission::{parse_knock_status, KnockRequest, KnockStatus};
use waddle_xmpp_client::push::CommandDriver;
use waddle_xmpp_client::xep::xep0215::is_reply_from;
use waddle_xmpp_client::{ClientError, ClientHandle};

use crate::error::client_error_to_waddle;
use crate::messaging_verbs::send_iq_with_timeout;
use crate::{WaddleClient, WaddleError};

/// Where our knock on a room call stands.
#[derive(uniffi::Enum, Clone, Debug, PartialEq, Eq)]
pub enum WaddleKnockStatus {
    /// A moderator has yet to answer. The knock runs out at `expires_at`
    /// (RFC 3339).
    Waiting { expires_at: String },
    /// We can join. Also the answer when nothing held us.
    Admitted,
    /// A moderator turned us away.
    Denied,
    /// Nobody answered in time.
    Expired,
    /// We have no knock in this call.
    None,
}

impl From<KnockStatus> for WaddleKnockStatus {
    fn from(status: KnockStatus) -> Self {
        match status {
            KnockStatus::Waiting { expires } => Self::Waiting {
                expires_at: expires.to_rfc3339_opts(SecondsFormat::AutoSi, true),
            },
            KnockStatus::Admitted => Self::Admitted,
            KnockStatus::Denied => Self::Denied,
            KnockStatus::Expired => Self::Expired,
            KnockStatus::None => Self::None,
        }
    }
}

/// The failure of a mixer `session-initiate`. Only here does a refusal say
/// that a knock can lift it.
pub(crate) fn join_error(error: &ClientError) -> WaddleError {
    match error {
        ClientError::StanzaError(refusal) if refusal.is_knock_required() => {
            WaddleError::KnockRequired {
                text: refusal.text.clone(),
            }
        }
        other => client_error_to_waddle(other),
    }
}

#[uniffi::export(async_runtime = "tokio")]
impl WaddleClient {
    /// Ask to be let into the call of `room_jid`, after a join failed with
    /// [`WaddleError::KnockRequired`]. Knocking while waiting moves the wait
    /// to this device. A refused knock is a [`WaddleError::Stanza`] whose
    /// condition says why: `item-not-found` (no live call), `not-allowed`
    /// (turned away too often), `forbidden` (locked or removed, see the
    /// text), `policy-violation` (asked too often), `resource-constraint`
    /// (too many waiting) or `service-unavailable` (try again).
    ///
    /// To bring a wait to this connection after a reconnect, read
    /// [`Self::knock_status`] first and knock only while it says `Waiting`
    /// and the person has not cancelled: otherwise this would be a new knock.
    /// Any refusal of that second knock but `item-not-found` leaves the wait
    /// standing, as while the call is locked: read it again later.
    pub async fn knock(&self, room_jid: String) -> Result<WaddleKnockStatus, WaddleError> {
        let (room, handle) = self.room_session(&room_jid).await?;
        ask_status(&handle, &room, KnockRequest::Knock).await
    }

    /// Where our knock on the call of `room_jid` stands, without knocking.
    pub async fn knock_status(&self, room_jid: String) -> Result<WaddleKnockStatus, WaddleError> {
        let (room, handle) = self.room_session(&room_jid).await?;
        ask_status(&handle, &room, KnockRequest::Read).await
    }

    /// Stop waiting for the call of `room_jid`, on every device of the
    /// account.
    pub async fn withdraw_knock(&self, room_jid: String) -> Result<(), WaddleError> {
        let (room, handle) = self.room_session(&room_jid).await?;
        ask_room(&handle, &room, KnockRequest::Withdraw)
            .await
            .map(drop)
    }
}

/// Put `request` to `room` and return the answer of the room itself.
async fn ask_room<C: CommandDriver>(
    driver: &C,
    room: &BareJid,
    request: KnockRequest,
) -> Result<Element, WaddleError> {
    let reply = send_iq_with_timeout(driver, request.to_iq(room))
        .await
        .map_err(|error| client_error_to_waddle(&error))?;
    if is_reply_from(&reply, &Jid::from(room.clone())) {
        Ok(reply)
    } else {
        Err(WaddleError::UntrustedReply)
    }
}

/// Where the knock stands after `request`.
async fn ask_status<C: CommandDriver>(
    driver: &C,
    room: &BareJid,
    request: KnockRequest,
) -> Result<WaddleKnockStatus, WaddleError> {
    parse_knock_status(&ask_room(driver, room, request).await?)
        .map(WaddleKnockStatus::from)
        .ok_or(WaddleError::MalformedResponse)
}

impl WaddleClient {
    async fn room_session(&self, room_jid: &str) -> Result<(BareJid, ClientHandle), WaddleError> {
        let room = self.require_bare_jid(room_jid)?;
        let handle = self.clone_handle().await.ok_or(WaddleError::NotConnected)?;
        Ok((room, handle))
    }
}

#[cfg(test)]
mod tests {
    use std::future::Future;
    use std::sync::Mutex;

    use super::*;
    use crate::test_support::offline_client;
    use waddle_xmpp_client::error::parse_stanza_error;
    use waddle_xmpp_client::ClientResult;

    fn refusal(condition: &str) -> ClientError {
        let error: Element = format!(
            "<iq xmlns='jabber:client' type='error' id='j1'><error type='auth'>\
             <forbidden xmlns='urn:ietf:params:xml:ns:xmpp-stanzas'/>\
             <text xmlns='urn:ietf:params:xml:ns:xmpp-stanzas'>Wait for a moderator.</text>\
             {condition}</error></iq>"
        )
        .parse()
        .expect("refusal");
        ClientError::StanzaError(parse_stanza_error(&error))
    }

    #[test]
    fn a_join_says_whether_a_knock_lifts_the_refusal() {
        let text = Some("Wait for a moderator.".to_owned());
        assert_eq!(
            join_error(&refusal(
                "<knock-required xmlns='urn:waddle:call-admission:0'/>"
            )),
            WaddleError::KnockRequired { text: text.clone() }
        );
        assert_eq!(
            join_error(&refusal("")),
            WaddleError::Stanza {
                condition: "forbidden".into(),
                text
            }
        );
    }

    #[test]
    fn a_wait_carries_when_it_runs_out() {
        let expires = "2026-12-24T18:05:00Z";
        assert_eq!(
            WaddleKnockStatus::from(KnockStatus::Waiting {
                expires: expires.parse().expect("time"),
            }),
            WaddleKnockStatus::Waiting {
                expires_at: expires.into()
            }
        );
    }

    /// Answers every request with one reply and keeps what was asked.
    struct Scripted {
        reply: Element,
        asked: Mutex<Vec<Element>>,
    }

    impl Scripted {
        fn new(from: &str, payload: &str) -> Self {
            Self {
                reply: format!(
                    "<iq xmlns='jabber:client' type='result' from='{from}' id='k1'>{payload}</iq>"
                )
                .parse()
                .expect("reply"),
                asked: Mutex::default(),
            }
        }
    }

    impl CommandDriver for Scripted {
        fn send_iq(&self, iq: Element) -> impl Future<Output = ClientResult<Element>> + '_ {
            self.asked.lock().expect("asked").push(iq);
            std::future::ready(Ok(self.reply.clone()))
        }
    }

    const ROOM: &str = "team@muc.waddle.test";
    const ADMITTED: &str = "<knock xmlns='urn:waddle:call-admission:0' status='admitted'/>";

    fn room() -> BareJid {
        ROOM.parse().expect("room")
    }

    #[tokio::test]
    async fn each_request_goes_to_the_room_once() {
        for (request, iq_type, payload) in [
            (KnockRequest::Knock, "set", "knock"),
            (KnockRequest::Read, "get", "knock"),
            (KnockRequest::Withdraw, "set", "withdraw"),
        ] {
            let driver = Scripted::new(ROOM, "");
            ask_room(&driver, &room(), request).await.expect("answer");
            let asked = driver.asked.lock().expect("asked");
            let [iq] = asked.as_slice() else {
                panic!("one request");
            };
            assert_eq!(iq.attr("to"), Some(ROOM));
            assert_eq!(iq.attr("type"), Some(iq_type));
            assert!(iq.has_child(payload, "urn:waddle:call-admission:0"));
        }
    }

    #[tokio::test]
    async fn only_the_room_itself_says_where_our_knock_stands() {
        for (from, payload, expected) in [
            (ROOM, ADMITTED, Ok(WaddleKnockStatus::Admitted)),
            (ROOM, "", Err(WaddleError::MalformedResponse)),
            (
                "team@muc.waddle.test/Mallory",
                ADMITTED,
                Err(WaddleError::UntrustedReply),
            ),
            (
                "other@muc.waddle.test",
                ADMITTED,
                Err(WaddleError::UntrustedReply),
            ),
        ] {
            let driver = Scripted::new(from, payload);
            assert_eq!(
                ask_status(&driver, &room(), KnockRequest::Read).await,
                expected,
                "{from}"
            );
        }
    }

    #[tokio::test]
    async fn knocking_needs_a_bare_room_address_and_a_session() {
        let client = offline_client();
        for (room, error) in [
            ("team@muc.waddle.test/alice", WaddleError::InvalidJid),
            ("team@muc.waddle.test", WaddleError::NotConnected),
        ] {
            assert_eq!(client.knock(room.into()).await, Err(error.clone()));
            assert_eq!(client.knock_status(room.into()).await, Err(error.clone()));
            assert_eq!(client.withdraw_knock(room.into()).await, Err(error));
        }
    }
}
