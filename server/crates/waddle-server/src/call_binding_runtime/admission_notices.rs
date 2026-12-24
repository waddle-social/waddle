//! Schedule notice delivery independently of media maintenance.

use std::sync::Arc;
use std::time::Duration;

use jid::{BareJid, FullJid};
use tokio_util::sync::CancellationToken;
use waddle_sfu::CallId;
use waddle_xmpp_core::OccupancySessionGeneration;

use super::{CallBindingManager, TenantBindingEntry};
use crate::call_waiting_room::NOTICE_WAKE;
use crate::server::routes::websocket::WebSocketState;

const NOTICE_TICK: Duration = Duration::from_secs(1);

impl CallBindingManager {
    pub(crate) fn spawn_admission_notices(manager: &Arc<Self>, stop: CancellationToken) {
        let weak = Arc::downgrade(manager);
        let mut tick = tokio::time::interval(NOTICE_TICK);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    () = stop.cancelled() => break,
                    _ = tick.tick() => {},
                    () = NOTICE_WAKE.notified() => {},
                }
                let Some(manager) = weak.upgrade() else {
                    break;
                };
                let Some(state) = manager
                    .state()
                    .ok()
                    .and_then(|app| app.bound_websocket_state())
                else {
                    continue;
                };
                for entry in manager.notice_entries() {
                    let manager = Arc::clone(&manager);
                    let state = Arc::clone(&state);
                    let work = Arc::clone(&entry);
                    entry.notice_maintenance.schedule(
                        false,
                        entry.persistence_stop.clone(),
                        stop.clone(),
                        move |_| async move { work.admission_notice_pass(&state, &manager).await },
                    ).await;
                }
            }
        });
    }

    fn notice_entries(&self) -> Vec<Arc<TenantBindingEntry>> {
        self.entries
            .iter()
            .filter(|entry| entry.muc_domain.is_some())
            .map(|entry| Arc::clone(entry.value()))
            .collect()
    }

    pub(crate) async fn moderator_joined_room(
        &self,
        room: &BareJid,
        device: &FullJid,
        generation: OccupancySessionGeneration,
    ) {
        let Ok(call) = CallId::try_new(room.as_str()) else {
            return;
        };
        let Ok(state) = self.state() else {
            return;
        };
        let Ok((_, entry)) = self.entry_for_existing(&state, &call) else {
            return;
        };
        let Some(services) = entry.services.upgrade() else {
            return;
        };
        if let Err(error) = entry
            .notice_delivery
            .joined(
                services.db.global(),
                &call,
                room.clone(),
                device.clone(),
                generation,
            )
            .await
        {
            tracing::debug!(%error, "Could not queue waiting-room notices for a moderator");
        }
    }

    #[cfg(feature = "test-support")]
    pub(crate) async fn admission_notice_pass_for_test(&self, state: &WebSocketState) {
        futures::future::join_all(self.notice_entries().into_iter().map(|entry| async move {
            entry.admission_notice_pass(state, self).await;
        }))
        .await;
    }
}

impl TenantBindingEntry {
    async fn admission_notice_pass(&self, state: &WebSocketState, manager: &CallBindingManager) {
        let Some(services) = self.services.upgrade() else {
            return;
        };
        if let Err(error) = self
            .notice_delivery
            .pass(state, manager, services.db.global(), &self.account_domain)
            .await
        {
            tracing::debug!(%error, "Admission notice pass failed");
        }
    }
}
