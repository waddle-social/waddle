//! Waiting-room moderator operations for the owner's database.

use std::sync::Arc;

use jid::{BareJid, FullJid};
use waddle_sfu::Identity;

use super::{CallBindingAuthority, CallBindingAuthorityError};
use crate::audit_trail::{current_trace_id, AuditActor};
use crate::call_binding::{CallBinding, CallBindingError};
use crate::call_waiting_room::moderation::{
    self, Decision, Outcome, Request, Selection, SelectionScope,
};
use crate::server::routes::websocket::handlers::iq::visitor_calls::closed_to;
use crate::server::routes::websocket::handlers::presence::call_knock_standing;
use crate::server::routes::websocket::WebSocketState;

impl CallBindingAuthority {
    pub(crate) async fn waiting_choices(
        &self,
        binding: &CallBinding,
        room: &BareJid,
        scope: &SelectionScope,
    ) -> Result<Vec<(BareJid, Selection)>, CallBindingAuthorityError> {
        self.check_owner(&binding.call_id)?;
        Ok(moderation::choices(&self.db, binding, room, scope)
            .await?
            .into_iter()
            .map(|(device, selection)| (device.to_bare(), selection))
            .collect())
    }

    pub(crate) async fn has_waiters(
        &self,
        binding: &CallBinding,
    ) -> Result<bool, CallBindingAuthorityError> {
        self.check_owner(&binding.call_id)?;
        Ok(moderation::has_waiters(&self.db, binding.id).await?)
    }

    pub(crate) async fn answer_wait(
        &self,
        expected: CallBinding,
        moderator: FullJid,
        request: Request,
        websocket: &WebSocketState,
    ) -> Result<Decision, CallBindingAuthorityError> {
        self.check_owner(&expected.call_id)?;
        let state = Arc::clone(&websocket.deps.app_state);
        let room: BareJid = expected
            .call_id
            .as_str()
            .parse()
            .map_err(|_| CallBindingError::InvalidRecord)?;
        let checked_device = if request.outcome == Outcome::Admit {
            let Some((device, _)) = moderation::choices(&self.db, &expected, &room, &request.scope)
                .await?
                .into_iter()
                .find(|(_, selection)| *selection == request.selection)
            else {
                return Ok(Decision::Missing);
            };
            let home = state
                .active_tenant_at_account_domain(device.domain().as_str())
                .ok_or(CallBindingError::UnresolvedParticipant)?;
            let visitor = home.xmpp_domain != self.account_domain;
            if closed_to(&state.tenant_resolver, &room, &device.to_bare()).is_some()
                || call_knock_standing(websocket, &room, &device, visitor)
                    .await
                    .is_err()
            {
                return Ok(Decision::Missing);
            }
            Some(device)
        } else {
            None
        };
        let projection = self.projection.lock().await;
        projection.ensure_attached()?;
        let tenant = self.account_domain.clone();
        let trace = current_trace_id();
        self.db
            .write(move |tx| {
                let secret = request.scope.occupant_secret.clone();
                Ok(moderation::decide(
                    tx,
                    &expected,
                    &tenant,
                    request,
                    crate::time::now_ms(),
                    trace,
                    |call, device| {
                        if checked_device.is_some_and(|checked| {
                            checked != *device
                                || closed_to(&state.tenant_resolver, &room, &device.to_bare())
                                    .is_some()
                        }) {
                            return Ok(None);
                        }
                        let manager = state
                            .call_binding_manager()
                            .ok_or(CallBindingError::UnresolvedParticipant)?;
                        let mut subjects = manager
                            .audit_subjects(
                                call,
                                &[
                                    Identity::from_jid(moderator),
                                    Identity::from_jid(device.clone()),
                                ],
                                None,
                                &secret,
                            )
                            .map_err(|error| {
                                tracing::debug!(%error, "Could not resolve a call participant");
                                CallBindingError::UnresolvedParticipant
                            })?
                            .into_iter();
                        match (subjects.next(), subjects.next()) {
                            (Some(actor), Some(subject)) => Ok(Some((
                                AuditActor::Participant(actor.subject),
                                subject.subject,
                            ))),
                            _ => Err(CallBindingError::UnresolvedParticipant),
                        }
                    },
                )?)
            })
            .await
    }
}
