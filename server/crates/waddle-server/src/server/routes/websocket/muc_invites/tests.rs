use super::{
    claim_invite, list_invites, record_invite_at, row_value, ActorRef, DbActor, DbQuery,
    OutstandingInvite, RecordOutcome, ValueExt, INVITE_TTL,
};
use crate::db::{Database, DatabaseConfig, DatabaseDriver, MigrationRunner};
use kameo::actor::Spawn;

struct Fixture {
    actor: ActorRef<DbActor>,
}

impl Fixture {
    async fn open(driver: DatabaseDriver) -> Option<Self> {
        let database = match driver {
            DatabaseDriver::Sqlite => Database::in_memory("muc-invite-ledger")
                .await
                .expect("open SQLite ledger"),
        };
        MigrationRunner::single()
            .run(&database)
            .await
            .expect("migrate invitation ledger");
        Some(Self {
            actor: DbActor::spawn(DbActor::new(database)),
        })
    }

    async fn close(self) {
        self.actor.kill();
    }
}

async fn recorded_timestamp(
    actor: &ActorRef<DbActor>,
    invite: &OutstandingInvite,
) -> chrono::DateTime<chrono::Utc> {
    let rows = actor
        .ask(DbQuery {
            sql: "SELECT created_at FROM muc_pending_invites WHERE room_jid = ? AND invitee_jid = ? AND inviter_jid = ?".to_owned(),
            params: vec![invite.room.to_string().into(), invite.invitee.to_string().into(), invite.inviter.to_string().into()],
        })
        .await
        .expect("read persisted timestamp");
    assert_eq!(rows.len(), 1);
    let value = row_value(&rows[0], 0)
        .expect("timestamp column")
        .as_string()
        .expect("timestamp text");
    chrono::DateTime::parse_from_rfc3339(&value)
        .expect("typed stored timestamp")
        .with_timezone(&chrono::Utc)
}

async fn assert_frozen_timestamp_dedup_and_claim(driver: DatabaseDriver) {
    let Some(fixture) = Fixture::open(driver).await else {
        return;
    };
    let actor = &fixture.actor;
    let invite = OutstandingInvite {
        room: "frozen-ledger@muc.example.com".parse().expect("room"),
        invitee: "bob@example.com".parse().expect("invitee"),
        inviter: "alice@example.com".parse().expect("inviter"),
    };
    let frozen = chrono::Utc::now() - chrono::Duration::days(2);
    assert_eq!(
        record_invite_at(actor.clone(), &invite, frozen)
            .await
            .expect("record frozen invitation"),
        RecordOutcome::New { created_at: frozen }
    );
    assert_eq!(recorded_timestamp(actor, &invite).await, frozen);
    assert_eq!(
        record_invite_at(actor.clone(), &invite, frozen + chrono::Duration::hours(1))
            .await
            .expect("deduplicate invitation"),
        RecordOutcome::AlreadyOutstanding
    );
    assert_eq!(
        recorded_timestamp(actor, &invite).await,
        frozen,
        "a duplicate must retain the authoritative original timestamp"
    );
    assert_eq!(
        list_invites(actor.clone(), &invite.room, &invite.invitee)
            .await
            .expect("list invitation"),
        vec![(invite.clone(), frozen)]
    );
    let wrong_inviter = OutstandingInvite {
        inviter: "mallory@example.com".parse().expect("other inviter"),
        ..invite.clone()
    };
    assert!(!claim_invite(actor.clone(), &wrong_inviter)
        .await
        .expect("reject wrong invitation identity"));
    assert!(claim_invite(actor.clone(), &invite)
        .await
        .expect("first decline claims invitation"));
    assert!(!claim_invite(actor.clone(), &invite)
        .await
        .expect("second decline cannot claim again"));
    assert!(list_invites(actor.clone(), &invite.room, &invite.invitee)
        .await
        .expect("list claimed invitation")
        .is_empty());

    let expired = chrono::Utc::now() - INVITE_TTL - chrono::Duration::days(1);
    record_invite_at(actor.clone(), &invite, expired)
        .await
        .expect("seed expired invitation");
    assert_eq!(
        record_invite_at(actor.clone(), &invite, frozen)
            .await
            .expect("refresh expired invitation"),
        RecordOutcome::New { created_at: frozen }
    );
    assert_eq!(recorded_timestamp(actor, &invite).await, frozen);
    fixture.close().await;
}

#[tokio::test]
async fn sqlite_record_invite_at_preserves_frozen_timestamp_dedup_and_claim() {
    assert_frozen_timestamp_dedup_and_claim(DatabaseDriver::Sqlite).await;
}
