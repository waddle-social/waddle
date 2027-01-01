//! Commands exchanged between native client handles and their driver.

use minidom::Element;
use tokio::sync::{oneshot, watch};

use crate::error::ClientResult;

/// Answers one queued IQ, and says whether it may still be sent.
#[derive(Debug)]
pub struct IqResponder {
    reply: oneshot::Sender<ClientResult<Element>>,
    retired: Option<watch::Receiver<bool>>,
}

impl IqResponder {
    /// Answer `reply`, and count as closed once `retired` turns true. That
    /// does not depend on the caller having run since.
    pub(crate) fn unless_retired(
        reply: oneshot::Sender<ClientResult<Element>>,
        retired: watch::Receiver<bool>,
    ) -> Self {
        Self {
            reply,
            retired: Some(retired),
        }
    }

    /// Whether the caller has gone or its session was retired. The driver
    /// checks this right before it hands the IQ to the transport.
    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.reply.is_closed()
            || self
                .retired
                .as_ref()
                .is_some_and(|retired| *retired.borrow())
    }

    /// Wait until the caller has gone.
    #[cfg(test)]
    pub(crate) async fn closed(&mut self) {
        self.reply.closed().await;
    }

    /// Answer the caller.
    ///
    /// # Errors
    ///
    /// Gives `result` back when the caller no longer waits for it.
    pub fn send(self, result: ClientResult<Element>) -> Result<(), ClientResult<Element>> {
        self.reply.send(result)
    }
}

impl From<oneshot::Sender<ClientResult<Element>>> for IqResponder {
    fn from(reply: oneshot::Sender<ClientResult<Element>>) -> Self {
        Self {
            reply,
            retired: None,
        }
    }
}

/// A typed command sent from [`crate::client::ClientHandle`] to the driver task.
#[derive(Debug)]
#[non_exhaustive]
pub enum XmppCommand {
    /// Send a raw stanza (fire-and-forget).
    SendStanza(Element),
    /// Send an IQ stanza and await a correlated result or error response.
    SendIq {
        /// Typed stanza carried by this event or request.
        stanza: Element,
        /// Peer expected to answer the pending IQ request.
        responder: IqResponder,
    },
    /// Disconnect the session cleanly.
    Disconnect,
}
