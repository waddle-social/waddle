//! T1-F10-04: Stale-generation fencing on SQL txs, outbox/room_observation, and CommandRegistry.

use std::sync::Arc;
use std::time::Duration;

use tempfile::tempdir;
use waddle_broker_core::boot_clock::{BootClock, FakeBootClock};
use waddle_broker_core::holder_pop::HolderKeypair;
use waddle_broker_core::identity::{CellRole, SpiffeId, TenantId};
use waddle_broker_core::placement::{FenceGeneration, PlacementLeaseStore, PlacementMode};
use waddle_broker_core::store::TenantQueryScope;
use waddle_server::db::placement_fence::assert_transaction_placement_lease;
use waddle_server::db::Database;
use waddle_server::db_params;
use waddle_server::room_effect_outbox::check_room_effect_lease_fence;
use waddle_tenancy::placement_turso::TursoPlacementLeaseStore;
use waddle_tenancy::quiesce::LocalLeaseGuard;
use waddle_xmpp::commands::{Action, Command, CommandContext, CommandRegistry, CommandResult};
use xmpp_parsers::iq::Iq;

#[tokio::test]
async fn stale_generation_fencing_blocks_sql_outbox_and_command_workers() {
    let dir = tempdir().expect("tempdir");
    let lease_store = Arc::new(
        TursoPlacementLeaseStore::open(&dir.path().join("placement.db"))
            .await
            .expect("open placement db"),
    );
    let tenant = TenantId::parse("acme.example").expect("valid tenant");
    let spiffe_a =
        SpiffeId::parse("spiffe://waddle.internal/ns/cell-a/sa/dedicated").expect("spiffe a");
    let spiffe_b =
        SpiffeId::parse("spiffe://waddle.internal/ns/cell-b/sa/dedicated").expect("spiffe b");
    let role = CellRole::parse("dedicated").expect("role");
    let holder_a = HolderKeypair::generate()
        .expect("kp a")
        .sign_channel_binding(&spiffe_a, &[0x11; 32]);
    let holder_b = HolderKeypair::generate()
        .expect("kp b")
        .sign_channel_binding(&spiffe_b, &[0x22; 32]);

    let lease1 = lease_store
        .claim(
            &tenant,
            &role,
            PlacementMode::DedicatedCell,
            &holder_a,
            10_000,
        )
        .await
        .expect("claim gen 1");
    let scope_gen1 = TenantQueryScope {
        tenant_id: tenant.clone(),
        holder: holder_a.clone(),
        placement_generation: lease1.generation,
    };

    // Transfer lease to holder_b at generation 2.
    let lease2 = lease_store
        .transfer(&tenant, &holder_a, &holder_b, lease1.generation, 10_000)
        .await
        .expect("transfer gen 2");
    assert_eq!(lease2.generation, FenceGeneration::new(2));
    let scope_gen2 = TenantQueryScope {
        tenant_id: tenant.clone(),
        holder: holder_b.clone(),
        placement_generation: lease2.generation,
    };

    // 1. Server SQLite transaction placement fence rejects gen 1 while allowing gen 2.
    let db = Database::in_memory("fence_sql")
        .await
        .expect("in-memory sqlite db");
    let conn = db.guard().await.expect("db guard");
    // The placement fence reads a shared-database lease table that the
    // per-tenant baseline does not carry; the fixture supplies it.
    conn.execute(
        "CREATE TABLE tenant_placement_leases (
            tenant_id                 TEXT PRIMARY KEY,
            cell_role                 TEXT NOT NULL,
            placement_mode            TEXT NOT NULL,
            holder_spiffe_id          TEXT NOT NULL,
            holder_incarnation_pubkey BLOB NOT NULL,
            holder_tls_exporter_proof BLOB NOT NULL,
            generation                INTEGER NOT NULL,
            expires_at_ms             INTEGER NOT NULL,
            transfer_state            TEXT NOT NULL,
            transfer_target_json      TEXT,
            updated_at_ms             INTEGER NOT NULL
        )",
        waddle_server::db_params![],
    )
    .await
    .expect("create placement lease table");
    conn.execute(
        "INSERT INTO tenant_placement_leases
         (tenant_id, cell_role, placement_mode, holder_spiffe_id, holder_incarnation_pubkey,
          holder_tls_exporter_proof, generation, expires_at_ms, transfer_state, updated_at_ms)
         VALUES (?1, 'dedicated', 'dedicated_cell', ?2, ?3, ?4, 2,
                 CAST((julianday('now') - 2440587.5) * 86400000.0 AS INTEGER) + 60000,
                 'active',
                 CAST((julianday('now') - 2440587.5) * 86400000.0 AS INTEGER))",
        db_params![
            tenant.as_str().to_owned(),
            holder_b.spiffe_id.as_str().to_owned(),
            holder_b.incarnation_pubkey.as_bytes().to_vec(),
            holder_b.tls_exporter_proof.as_bytes().to_vec()
        ],
    )
    .await
    .expect("seed active gen 2 lease row");
    drop(conn);

    let mut tx = db.begin().await.expect("begin tx");
    assert!(assert_transaction_placement_lease(&mut tx, &scope_gen1)
        .await
        .is_err());
    assert!(assert_transaction_placement_lease(&mut tx, &scope_gen2)
        .await
        .is_ok());
    tx.rollback().await.expect("rollback");

    // 2. Outbox / room_observation local guard fails closed upon revocation or clock jump.
    let clock = Arc::new(FakeBootClock::new(Duration::from_secs(10)));
    let guard = LocalLeaseGuard::from_sent(
        Arc::clone(&clock) as Arc<dyn BootClock>,
        tenant.clone(),
        lease1.generation,
        clock.now().expect("now"),
        Duration::from_secs(10),
        Duration::from_secs(2),
    )
    .expect("local lease guard");
    assert!(check_room_effect_lease_fence(Some(&guard)));
    guard.revoke_locally();
    assert!(!check_room_effect_lease_fence(Some(&guard)));

    // 3. CommandRegistry rejects gen 1 workers once generation advances to 2.
    let cmd_reg = CommandRegistry::for_tenant_with_clock(
        tenant.clone(),
        Some(1),
        clock as Arc<dyn BootClock>,
    );
    cmd_reg
        .register("acme:op", "Op", |ctx| async {
            CommandResult::Completed {
                session_id: ctx.command.session_id,
                form: None,
                notes: vec![],
            }
        })
        .await;
    cmd_reg.set_placement_generation(Some(2)).await;
    let stale_cmd = cmd_reg
        .dispatch(CommandContext {
            from: "alice@acme.example/web".parse().expect("jid"),
            authenticated_user_id: Some("alice@acme.example".to_owned()),
            iq: Iq::Set {
                from: None,
                to: None,
                id: "iq-stale-1".to_owned(),
                payload: "<query xmlns='urn:test'/>".parse().expect("xml"),
            },
            command: Command::new("acme:op").with_action(Action::Execute),
            tenant_id: Some(tenant),
            placement_generation: Some(1),
            cancel_rx: None,
            chunk_tx: None,
        })
        .await;
    assert!(matches!(stale_cmd, CommandResult::Error(_)));
}
