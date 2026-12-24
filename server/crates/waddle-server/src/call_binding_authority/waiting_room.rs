//! Waiting-room moderator operations for the owner's database.

use std::sync::Arc;

use jid::{BareJid, FullJid};
use waddle_sfu::Identity;

use super::{CallBindingAuthority, CallBindingAuthorityError};
use crate::audit_trail::{current_trace_id, AuditActor};
use crate::call_binding::CallBinding;
use crate::call_waiting_room::moderation::{self, Decision, Request, Selection, SelectionScope};
use crate::server::AppState;

impl CallBindingAuthority {
    pub(crate) async fn waiting_choices(
        &self,
        binding: &CallBinding,
        room: &BareJid,
        scope: &SelectionScope,
    ) -> Result<Vec<(BareJid, Selection)>, CallBindingAuthorityError> {
        self.check_owner(&binding.call_id)?;
        Ok(moderation::choices(&self.db, binding, room, scope).await?)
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
        state: Arc<AppState>,
    ) -> Result<Decision, CallBindingAuthorityError> {
        self.check_owner(&expected.call_id)?;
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
                        let mut subjects = state
                            .call_binding_manager()?
                            .audit_subjects(
                                call,
                                &[
                                    Identity::from_jid(moderator),
                                    Identity::from_jid(device.clone()),
                                ],
                                None,
                                &secret,
                            )
                            .ok()?
                            .into_iter();
                        let actor = AuditActor::Participant(subjects.next()?.subject);
                        Some((actor, subjects.next()?.subject))
                    },
                )?)
            })
            .await
    }
}
