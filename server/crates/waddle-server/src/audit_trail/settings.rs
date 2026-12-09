//! Changes to a tenant's call settings in its audit trail.
//!
//! The tenant's database keeps the settings last compared with the trail
//! (`call_settings_recorded`). The comparison and the records it produces
//! commit together, so replicas that see the same change record it once.

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::implementation::{decode_uuid, insert_record, AuditKind, InsertRecord, MAX_READ_PAGE};
use super::{AuditActor, AuditService, AuditTrailError, AuditTrailStore};
use crate::db::{write_settled, Settle};
use crate::server::tenant_call_settings::{CallSettingChange, TenantCallSettings};

const EVENT_TYPE: &str = "call_setting_changed";

/// One policy change: a call setting whose value in force for the tenant
/// changed, with the value before and after.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallSettingChangeRecord {
    pub record_id: Uuid,
    pub occurred_at_ms: i64,
    pub actor: AuditActor,
    pub change: CallSettingChange,
}

#[derive(Serialize, Deserialize)]
struct Payload {
    actor: AuditActor,
    change: CallSettingChange,
}

impl AuditTrailStore {
    /// Compare `settings`, the call settings in force for this tenant, with
    /// those last recorded, append one record per setting that changed and
    /// remember `settings`. Returns the changes recorded.
    ///
    /// The first settings a database sees, and settings recorded in a shape
    /// this version cannot read, are remembered without a record: there is
    /// no earlier value to name.
    pub async fn record_call_settings(
        &self,
        settings: &TenantCallSettings,
        now_ms: i64,
    ) -> Result<Vec<CallSettingChange>, AuditTrailError> {
        let settings = settings.clone();
        write_settled::<_, AuditTrailError, _>(&self.db, move |tx| {
            let recorded = tx
                .query_one(
                    "SELECT settings_json FROM call_settings_recorded WHERE singleton = 1",
                    (),
                )?
                .map(|row| row.get::<String>(0))
                .transpose()?
                .and_then(|json| serde_json::from_str::<TenantCallSettings>(&json).ok());
            if recorded.as_ref() == Some(&settings) {
                return Ok(Settle::Rollback(Vec::new()));
            }
            let changes = recorded
                .as_ref()
                .map(|previous| settings.changes_since(previous))
                .unwrap_or_default();
            for change in &changes {
                let record_id = Uuid::new_v4();
                insert_record(
                    tx,
                    InsertRecord {
                        record_id,
                        occurred_at_ms: now_ms,
                        kind: AuditKind::Call,
                        event_type: EVENT_TYPE,
                        room: None,
                        space: None,
                        call_id: None,
                        binding_id: None,
                        payload_json: serde_json::to_string(&Payload {
                            actor: AuditActor::Service(AuditService::TenantConfiguration),
                            change: change.clone(),
                        })?,
                        correlation_id: record_id.to_string(),
                        trace_id: None,
                    },
                )?;
            }
            tx.execute(
                "INSERT INTO call_settings_recorded (singleton, settings_json, recorded_at_ms) \
                 VALUES (1, ?, ?) ON CONFLICT (singleton) DO UPDATE SET \
                 settings_json = excluded.settings_json, recorded_at_ms = excluded.recorded_at_ms",
                crate::db_params![serde_json::to_string(&settings)?, now_ms],
            )?;
            Ok(Settle::Commit(changes))
        })
        .await
    }

    /// The tenant's call setting changes, newest first. Caller must already
    /// be authorized to read the tenant's call trail.
    pub async fn read_call_setting_changes(
        &self,
        limit: u32,
    ) -> Result<Vec<CallSettingChangeRecord>, AuditTrailError> {
        let conn = self.db.guard().await?;
        let mut rows = conn
            .query(
                "SELECT record_id, occurred_at_ms, payload_json FROM audit_records \
                 WHERE kind = 'call' AND event_type = ? \
                 ORDER BY occurred_at_ms DESC, record_id DESC LIMIT ?",
                crate::db_params![EVENT_TYPE, i64::from(limit.min(MAX_READ_PAGE))],
            )
            .await?;
        let mut records = Vec::new();
        while let Some(row) = rows.next().await? {
            let payload: Payload = serde_json::from_str(&row.get::<String>(2)?)?;
            records.push(CallSettingChangeRecord {
                record_id: decode_uuid(&row.get::<String>(0)?)?,
                occurred_at_ms: row.get(1)?,
                actor: payload.actor,
                change: payload.change,
            });
        }
        Ok(records)
    }
}
