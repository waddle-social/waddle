use serde::{Serialize, Serializer};
use uuid::Uuid;
use waddle_sfu::{CallId, CallRoomOwner};
use waddle_xmpp::admin::{
    NS_ADMIN_AUDIT_EXPORT, NS_ADMIN_AUDIT_LIST, NS_ADMIN_CALLS_END, NS_ADMIN_CALLS_END_ALL,
    NS_ADMIN_CALLS_LIST,
};
use waddle_xmpp::commands::Action;

use super::implementation::{insert_record, AuditKind, InsertRecord};
use super::{
    current_trace_id, AccountSubject, AuditActor, AuditFilters, AuditResult, AuditTrailError,
};
use crate::call_binding::BindingId;
use crate::db::WriteTransaction;

/// Only these two actors can run live-call administration commands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CallAdmin {
    TenantOwner(AccountSubject),
    DeploymentOperator(Uuid),
}

impl From<CallAdmin> for AuditActor {
    fn from(admin: CallAdmin) -> Self {
        match admin {
            CallAdmin::TenantOwner(owner) => Self::TenantOwner(owner),
            CallAdmin::DeploymentOperator(id) => Self::DeploymentOperator(id),
        }
    }
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum OwnerCallNode {
    List,
    End,
    EndAll,
    AuditList,
    AuditExport,
}

impl OwnerCallNode {
    pub(crate) fn parse(node: &str) -> Option<Self> {
        match node {
            NS_ADMIN_AUDIT_LIST => Some(Self::AuditList),
            NS_ADMIN_AUDIT_EXPORT => Some(Self::AuditExport),
            NS_ADMIN_CALLS_LIST => Some(Self::List),
            NS_ADMIN_CALLS_END => Some(Self::End),
            NS_ADMIN_CALLS_END_ALL => Some(Self::EndAll),
            _ => None,
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case", tag = "command")]
pub(crate) enum OwnerCallCommand<'a> {
    List {
        live_count: usize,
    },
    EndPrompt {
        live_count: usize,
    },
    EndAllPrompt,
    End {
        binding_id: Option<BindingId>,
        #[serde(skip)]
        call_id: Option<&'a CallId>,
        requested_count: u64,
    },
    EndAll {
        requested_count: u64,
    },
    AuditRead {
        filters: &'a AuditFilters,
        export: bool,
    },
    Action {
        node: OwnerCallNode,
        #[serde(serialize_with = "serialize_action")]
        action: Action,
    },
}

fn serialize_action<S: Serializer>(action: &Action, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(action.as_str())
}

#[derive(Serialize)]
struct Payload<'a> {
    actor: AuditActor,
    result: AuditResult,
    #[serde(flatten)]
    command: OwnerCallCommand<'a>,
}

impl OwnerCallCommand<'_> {
    pub(crate) fn append(
        self,
        tx: &mut WriteTransaction<'_, '_>,
        occurred_at_ms: i64,
        actor: CallAdmin,
        result: AuditResult,
    ) -> Result<(), AuditTrailError> {
        let record_id = Uuid::new_v4();
        let event_type = match self {
            Self::List { .. } => "owner_calls_listed",
            Self::EndPrompt { .. } => "owner_call_end_prompted",
            Self::EndAllPrompt => "owner_calls_end_all_prompted",
            Self::End { .. } => "owner_call_end_requested",
            Self::EndAll { .. } => "owner_calls_end_all_requested",
            Self::AuditRead { export: false, .. } => "operator_audit_read",
            Self::AuditRead { export: true, .. } => "operator_audit_exported",
            Self::Action { .. } => "owner_call_command_action",
        };
        let (binding_id, call_id) = match self {
            Self::End {
                binding_id,
                call_id,
                ..
            } => (binding_id, call_id),
            _ => (None, None),
        };
        let room = call_id.and_then(|id| match CallRoomOwner::parse(id.as_str()) {
            Some(CallRoomOwner::MucRoom(room)) => Some(room),
            _ => None,
        });
        insert_record(
            tx,
            InsertRecord {
                record_id,
                occurred_at_ms,
                kind: AuditKind::Call,
                event_type,
                room: room.as_ref(),
                space: None,
                call_id,
                binding_id: call_id.and(binding_id),
                payload_json: serde_json::to_string(&Payload {
                    actor: actor.into(),
                    result,
                    command: self,
                })?,
                correlation_id: record_id.to_string(),
                trace_id: current_trace_id(),
            },
        )
    }
}
