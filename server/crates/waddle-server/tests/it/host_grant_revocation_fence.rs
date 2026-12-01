//! The acknowledged revocation fence of the host-grant authority (ADR-0020
//! D5; gates G12 and G16), at the canonical store and the replica's gate.
//!
//! A revoke takes effect at its PostgreSQL commit and is acknowledged once
//! every replica that may still decide has installed its generation: a
//! replica holds a lease, installs each scope's new generation before it
//! records it, and acts on a decision only while the decision's ticket is
//! current. These cases drive two replicas' gates on one database: the
//! acknowledgement of a live pair, the wait for a replica that stopped
//! renewing and what that replica may still do, the return of a lapsed
//! replica under a new registration, a renewal answered after the lease it
//! renews ran out, and the queue in front of the scope's guard that keeps
//! overlapping acceptances from holding a revoke back.
//!
//! The operator subcommands (`waddle-server host-grant`) run as the server
//! binary against the same database: an account's grants are listed and
//! revoked in every room, and the command reports the fence's answer for
//! every room, the first time and when it is repeated.
//!
//! They need PostgreSQL only, and no SpiceDB runs beside them: the
//! acknowledgement never consults the projection. A lane that sets
//! `WADDLE_TEST_REQUIRE_POSTGRES=1` fails them without PostgreSQL.
#![cfg(feature = "test-support")]

// The shared host-grant fixture serves several suites; this one uses a subset.
#[allow(dead_code)]
#[path = "host_grant_support/mod.rs"]
mod host_grant_support;
// The shared ingress fixture serves several suites; this one uses a subset.
#[allow(dead_code)]
#[path = "ingress_support.rs"]
mod ingress_support;

use std::sync::Arc;
use std::time::{Duration, Instant};

use host_grant_support::{bare, served, GrantFixture, OWNER, PEER, SENDER};
use jid::BareJid;
use tokio::sync::Notify;
use waddle_server::db::{Database, DatabaseConfig, DatabaseDriver};
use waddle_server::ingress::commit::commit_submission;
use waddle_server::ingress::IngressDecisionClass;
use waddle_server::permissions::host_grant::{
    EnrolledScopes, FenceAcknowledgement, GrantGeneration, HostGrantAction, HostGrantAttachment,
    HostGrantGate, HostGrantStore, ManagedRoomGrants, MutationReceipt, RoomAffiliation, RoomGate,
    FENCE_ACKNOWLEDGEMENT_DEADLINE, FENCE_LEASE_TTL, FENCE_TICK,
};

/// One replica of the fixture's deployment: a store on a pool of its own,
/// its enrolled set, and a gate that holds an attachment.
struct Replica {
    gate: HostGrantGate,
}

impl Replica {
    /// The replica's decision for the fixture's room.
    async fn decide(&self, room: &BareJid) -> ManagedRoomGrants {
        match self.gate.room(room).await {
            RoomGate::Managed(grants) => grants,
            other => panic!("the replica does not decide the managed room: {other:?}"),
        }
    }

    async fn unavailable(&self, room: &BareJid) -> bool {
        matches!(self.gate.room(room).await, RoomGate::Unavailable)
    }

    fn suspend(&self, suspended: bool) {
        self.gate
            .fence()
            .expect("a PostgreSQL gate has a fence")
            .suspend_for_test(suspended);
    }
}

/// Record a revoke of `account` by the room's owner and answer its
/// generation.
async fn revoke(fixture: &GrantFixture, account: &str) -> GrantGeneration {
    let receipt = fixture
        .set(OWNER, account, RoomAffiliation::None)
        .await
        .expect("revoke");
    assert!(matches!(receipt, MutationReceipt::Recorded(_)));
    receipt.record().generation
}

/// Read the fence until it answers `expected`, for at most `limit`.
async fn fence_reads(
    fixture: &GrantFixture,
    generation: GrantGeneration,
    expected: FenceAcknowledgement,
    limit: Duration,
) {
    let deadline = Instant::now() + limit;
    loop {
        let reading = fixture
            .store
            .revocation_fence(fixture.scope.lifecycle, generation)
            .await
            .expect("fence reading");
        if reading == expected {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "the fence reads {reading:?}, not {expected:?}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn a_replica_without_an_attachment_holds_no_lease() {
    let Some(fixture) = GrantFixture::active("hg_fence_unattached").await else {
        return;
    };
    let enrolled = EnrolledScopes::watch(fixture.store.clone());
    enrolled.refresh().await.expect("enrolled set");
    let gate = HostGrantGate::with_enrolled_scopes(fixture.store.clone(), enrolled);
    assert!(matches!(
        gate.room(&fixture.scope.room).await,
        RoomGate::Unavailable
    ));
    let fence = gate.fence().expect("fence");
    fence.start();
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert!(!fence.leased());
    assert_eq!(
        fixture
            .store
            .revocation_fence(fixture.scope.lifecycle, fixture.generation().await)
            .await
            .expect("fence reading"),
        FenceAcknowledgement::Acknowledged { replicas: 0 }
    );
    fixture.close().await;
}
