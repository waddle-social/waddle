//! JavaScript client method that learns federated authors' display names.
//!
//! The admission rules (own domain, rooms, in-flight de-duplication, negative
//! caching, concurrency and per-minute budgets) live in the shared
//! [`RemoteNamePolicy`]; this module only supplies the browser clock, the IQ
//! round trip and the waiting.

use std::cell::RefCell;
use std::rc::Rc;

use jid::{BareJid, Jid};
use minidom::Element;
use waddle_xmpp_client::{resolve_remote_name, Admission, ClientError, LookupSubject, SkipReason};
use wasm_bindgen::prelude::{wasm_bindgen, JsValue};
use wasm_bindgen_futures::future_to_promise;

use crate::commands::{send_iq_roundtrip, sleep_ms};
use crate::state::WaddleClientInner;
use crate::{Promise, WaddleClient};

/// How long one call waits for capacity before giving up without caching.
const MAX_WAIT_MS: u64 = 30_000;
/// Poll interval while another call is already resolving the same JID.
const IN_FLIGHT_POLL_MS: u64 = 200;

#[wasm_bindgen]
impl WaddleClient {
    /// Resolve the display name of a federated author. `jid` is the author's
    /// real JID (a resource is ignored). Resolves to the name, or `null` when
    /// none is known and none will be fetched: the JID is on the viewer's own
    /// domain, is a room or an occupant of one, a lookup failed recently, or
    /// the lookup budget ran out. A name beyond the account handle is returned without a
    /// fetch; a fetched name is recorded in the same directory
    /// [`Self::display_name`] reads, so a later stamped name still wins.
    pub fn resolve_display_name(&self, jid: String) -> Promise {
        let inner = self.inner.clone();
        future_to_promise(async move {
            Ok(resolve(inner, &jid)
                .await
                .map_or(JsValue::NULL, |name| JsValue::from_str(&name)))
        })
    }
}

fn now_ms() -> u64 {
    // `Date.now()` is a non-negative integral millisecond count.
    js_sys::Date::now() as u64
}

async fn resolve(inner: Rc<RefCell<WaddleClientInner>>, raw: &str) -> Option<String> {
    let full: Jid = raw.parse().ok()?;
    let bare: BareJid = full.to_bare();
    let (directory, viewer_domain, anonymous_occupant) = {
        let state = inner.borrow();
        let directory = state.display_names.clone();
        let own: Option<Jid> = state.config.jid.parse().ok();
        let viewer_domain = own.map(|own| own.domain().as_str().to_string())?;
        let occupant = full.resource().is_some() && directory.is_room(&bare);
        (directory, viewer_domain, occupant)
    };
    if anonymous_occupant {
        return None;
    }
    let mut waited_ms = 0u64;
    loop {
        // An account handle still needs a vCard lookup, subject to the same
        // admission limits as a missing name.
        let known = directory.display_name(&bare).filter(|name| {
            name != bare.as_str() && bare.node().is_none_or(|node| name != node.as_str())
        });
        let admission = {
            let mut state = inner.borrow_mut();
            state.remote_names.request(
                LookupSubject {
                    jid: &bare,
                    viewer_domain: &viewer_domain,
                    name_known: known.is_some(),
                    is_room: directory.is_room(&bare),
                },
                now_ms(),
            )
        };
        let wait_ms = match admission {
            Admission::Skip(SkipReason::NameKnown) => return known,
            Admission::Skip(_) => return None,
            Admission::Start => break,
            Admission::InFlight => IN_FLIGHT_POLL_MS,
            Admission::Throttled { retry_after_ms } => retry_after_ms,
        };
        if waited_ms.saturating_add(wait_ms) > MAX_WAIT_MS {
            return None;
        }
        let (sleep, _cancel) = sleep_ms(u32::try_from(wait_ms).unwrap_or(u32::MAX));
        sleep.await;
        waited_ms = waited_ms.saturating_add(wait_ms);
    }

    let resolved = resolve_remote_name(&bare, |iq: Element| {
        let inner = inner.clone();
        async move {
            match send_iq_roundtrip(&inner, iq).await {
                Ok(reply) => reply,
                Err(_) => Err(ClientError::TransportClosed),
            }
        }
    })
    .await;
    if let Some(name) = resolved.name.as_deref() {
        directory.record(&bare, name);
    }
    inner
        .borrow_mut()
        .remote_names
        .finish(&bare, resolved.outcome, now_ms());
    resolved.name
}
