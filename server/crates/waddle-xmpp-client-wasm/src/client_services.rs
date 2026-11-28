//! JavaScript client methods for the account's own services and each
//! room's call service, discovered once per session through the shared
//! resolver in `waddle_xmpp_client::discovery`.

use std::collections::HashMap;

use super::{
    future_to_promise, js_error, send_iq_command, to_js_value, wasm_bindgen, BareJid, JsValue,
    Promise, Rc, RefCell, Serialize, WaddleClient, WaddleClientInner,
};
use waddle_xmpp_client::discovery::{
    discover_component_services_with, discover_room_call_service_with, DiscoveredComponentServices,
};

/// Discovery results for the current session. `generation` advances on
/// every connect and disconnect, so a walk that started in an earlier
/// session never stores its answer in this one.
#[derive(Default)]
pub(crate) struct ServiceCache {
    generation: u64,
    account: Option<DiscoveredComponentServices>,
    room_calls: HashMap<BareJid, Option<BareJid>>,
}

impl ServiceCache {
    pub(crate) fn reset(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.account = None;
        self.room_calls.clear();
    }
}

/// JS-facing account services. `push`, `community` and `calls` are absent
/// when the deployment lists no such service.
#[derive(Debug, Serialize)]
pub struct WaddleAccountServices {
    /// XEP-0045 MUC service hosting the account's home rooms.
    pub muc: String,
    /// XEP-0503 Spaces service.
    pub spaces: String,
    /// XEP-0357 App Server that registers push devices.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub push: Option<String>,
    /// Community pubsub service hosting the XEP-0472 feed and events.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub community: Option<String>,
    /// XEP-0272 group-call mixer for rooms on the account's MUC service.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub calls: Option<String>,
}

impl From<&DiscoveredComponentServices> for WaddleAccountServices {
    fn from(services: &DiscoveredComponentServices) -> Self {
        Self {
            muc: services.muc.to_string(),
            spaces: services.spaces.to_string(),
            push: services.push.as_ref().map(ToString::to_string),
            community: services.community.as_ref().map(ToString::to_string),
            calls: services.calls.as_ref().map(ToString::to_string),
        }
    }
}

fn account_domain(inner: &Rc<RefCell<WaddleClientInner>>) -> Result<String, JsValue> {
    let jid = inner.borrow().config.jid.clone();
    let bare: BareJid = jid
        .split('/')
        .next()
        .unwrap_or_default()
        .parse()
        .map_err(|_| js_error("configured account JID is not a bare JID"))?;
    Ok(bare.domain().to_string())
}

async fn account_services(
    inner: &Rc<RefCell<WaddleClientInner>>,
) -> Result<DiscoveredComponentServices, JsValue> {
    let generation = {
        let borrowed = inner.borrow();
        if let Some(account) = borrowed.services.account.as_ref() {
            return Ok(account.clone());
        }
        borrowed.services.generation
    };
    let domain = account_domain(inner)?;
    let services =
        discover_component_services_with(&domain, |iq| send_iq_command(inner.clone(), iq))
            .await
            .map_err(|err| js_error(format!("account domain cannot name a service: {err}")))?;
    let mut borrowed = inner.borrow_mut();
    if borrowed.services.generation == generation {
        borrowed.services.account = Some(services.clone());
    }
    Ok(services)
}

#[wasm_bindgen]
impl WaddleClient {
    /// The services the account's own domain lists in XEP-0030
    /// `disco#items`, classified by their `disco#info`; discovered once per
    /// session. Resolves `{ muc, spaces, push?, community?, calls? }`.
    pub fn account_services(&self) -> Promise {
        let inner = self.inner.clone();
        future_to_promise(async move {
            let services = account_services(&inner).await?;
            to_js_value(&WaddleAccountServices::from(&services))
        })
    }

    /// The group-call mixer for `room_jid`, or `null` when the room's own
    /// deployment advertises none (the call UI is hidden then). A room on
    /// the account's MUC service uses the account's mixer; a room on
    /// another server uses the `conference/audio-video` Muji mixer listed
    /// by the domain that lists the room's MUC service. Cached per room
    /// service for the session.
    pub fn room_call_service(&self, room_jid: String) -> Promise {
        let inner = self.inner.clone();
        future_to_promise(async move {
            let room: BareJid = room_jid
                .parse()
                .map_err(|_| js_error(format!("invalid room JID: {room_jid}")))?;
            let service = BareJid::from_parts(None, room.domain());
            let account = account_services(&inner).await?;
            let generation = {
                let borrowed = inner.borrow();
                if let Some(mixer) = borrowed.services.room_calls.get(&service) {
                    return Ok(mixer
                        .as_ref()
                        .map_or(JsValue::NULL, |mixer| JsValue::from_str(mixer.as_str())));
                }
                borrowed.services.generation
            };
            let mixer = discover_room_call_service_with(&room, &account, |iq| {
                send_iq_command(inner.clone(), iq)
            })
            .await;
            let mut borrowed = inner.borrow_mut();
            if borrowed.services.generation == generation {
                borrowed.services.room_calls.insert(service, mixer.clone());
            }
            Ok(mixer.map_or(JsValue::NULL, |mixer| JsValue::from_str(mixer.as_str())))
        })
    }
}
