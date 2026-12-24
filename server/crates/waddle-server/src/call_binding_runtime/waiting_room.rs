//! Route waiting-room moderator operations to the call's owner.

use jid::{BareJid, FullJid};

use super::{CallBindingManager, CallBindingManagerError};
use crate::call_binding::CallBinding;
use crate::call_waiting_room::moderation::{Decision, Outcome, Request, Selection, SelectionScope};

impl CallBindingManager {
    pub(crate) async fn waiting_choices(
        &self,
        binding: &CallBinding,
        room: &BareJid,
        scope: &SelectionScope,
    ) -> Result<Vec<(BareJid, Selection)>, CallBindingManagerError> {
        let state = self.state()?;
        let (_, entry) = self.entry_for_existing(&state, &binding.call_id)?;
        Ok(entry
            .authority
            .waiting_choices(binding, room, scope)
            .await?)
    }

    pub(crate) async fn has_waiters(
        &self,
        binding: &CallBinding,
    ) -> Result<bool, CallBindingManagerError> {
        let state = self.state()?;
        let (_, entry) = self.entry_for_existing(&state, &binding.call_id)?;
        Ok(entry.authority.has_waiters(binding).await?)
    }

    pub(crate) async fn answer_wait(
        &self,
        binding: CallBinding,
        moderator: FullJid,
        selection: Selection,
        outcome: Outcome,
        scope: SelectionScope,
    ) -> Result<Decision, CallBindingManagerError> {
        let state = self.state()?;
        let (_, entry) = self.entry_for_existing(&state, &binding.call_id)?;
        Ok(entry
            .authority
            .answer_wait(
                binding,
                moderator,
                Request {
                    selection,
                    outcome,
                    scope,
                },
                state,
            )
            .await?)
    }
}
