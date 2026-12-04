use std::path::Path;

use uuid::Uuid;
use waddle_broker_core::admission::AttemptId;
use waddle_tenancy::{TenantDb, TenantDbOptions};

pub async fn load_attempt_ids(data_dir: &Path) -> Vec<AttemptId> {
    let db = TenantDb::open(data_dir.join("admission.db"), TenantDbOptions::default())
        .await
        .expect("open admission database");
    let rows = db
        .query("SELECT attempt_id FROM admission_attempts", Vec::new())
        .await
        .expect("query admission_attempts");
    rows.iter()
        .map(|row| {
            let id = row.text(0).expect("attempt id");
            AttemptId::from_uuid(Uuid::parse_str(id).expect("attempt uuid"))
        })
        .collect()
}
