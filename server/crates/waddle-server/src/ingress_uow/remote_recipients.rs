//! The local account a remote sender's direct message is addressed to,
//! asserted in the acceptance transaction (ADR-0020 D7, D8; gate G18).

use jid::BareJid;

use super::{IngressUowError, IngressUowTransaction};
use crate::db::WriteTransaction;
use crate::permissions::host_grant::{ServedAccountDomains, SubjectHome};

/// Whether the recipient of a remote sender's direct message is an account
/// of this deployment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecipientAssertion {
    /// An account row holds the address and the ledger of retired JIDs does
    /// not.
    Asserted,
    /// No account holds the address, or the ledger holds it.
    Unknown,
}

/// Reads of the account a remote sender writes to.
#[derive(Debug, Default, Clone, Copy)]
pub struct RemoteRecipientRepository;

impl RemoteRecipientRepository {
    /// Assert that `recipient` is an account of this deployment, at one of
    /// the `served` account domains, that has not been retired.
    ///
    /// The account is looked up by the keys every existence check reads
    /// (`auth::directory::account_lookup_keys`): its tenant and localpart
    /// against the account rows' tenant and lookup key, so an account of
    /// another tenant with the same localpart is not this one, and its bare
    /// JID against the native rows'. The
    /// account side's check before the acceptance reads the same keys, so
    /// the two agree on every row; a row without a lookup key, which only a
    /// case-variant twin of a keyed row is after the startup pass, is no
    /// account to either.
    ///
    /// On PostgreSQL the row found is locked `FOR KEY SHARE` until the
    /// acceptance commits: a retirement deletes the row, and that delete
    /// waits for the lock, while an update of the row that changes no key
    /// column does not. A retirement (whose ledger row commits with that delete)
    /// therefore either committed before this read and is seen, or retires
    /// the account after the acceptance committed. SQLite runs one writing
    /// transaction at a time. A native account without an account row is an
    /// account too, as for an extension's requester.
    pub async fn assert_recipient(
        tx: &mut IngressUowTransaction<'_>,
        recipient: &BareJid,
        served: &ServedAccountDomains,
    ) -> Result<RecipientAssertion, IngressUowError> {
        let Some(keys) = recipient_keys(recipient, served) else {
            return Ok(RecipientAssertion::Unknown);
        };
        let mut rows = tx
            .transaction_mut()
            .query(
                RECIPIENT_ACCOUNT_SQL,
                crate::db_params![keys.tenant, keys.localpart],
            )
            .await?;
        let held = rows.next().await?.is_some();
        drop(rows);
        if !held {
            let mut rows = tx
                .transaction_mut()
                .query(RECIPIENT_NATIVE_SQL, crate::db_params![keys.jid])
                .await?;
            let native_held = rows.next().await?.is_some();
            drop(rows);
            if !native_held {
                return Ok(RecipientAssertion::Unknown);
            }
        }
        let mut rows = tx
            .transaction_mut()
            .query(RECIPIENT_RETIRED_SQL, crate::db_params![keys.ledger])
            .await?;
        Ok(recipient_assertion(rows.next().await?.is_some()))
    }

    /// [`Self::assert_recipient`] inside a synchronous write closure: the
    /// same reads in the same order and the same answer. Called only by the
    /// equivalence suite until the commit transaction runs as one closure.
    #[cfg(feature = "test-support")]
    pub fn assert_recipient_in_write(
        tx: &mut WriteTransaction<'_, '_>,
        recipient: &BareJid,
        served: &ServedAccountDomains,
    ) -> Result<RecipientAssertion, IngressUowError> {
        let Some(keys) = recipient_keys(recipient, served) else {
            return Ok(RecipientAssertion::Unknown);
        };
        let held = tx
            .query_one(
                RECIPIENT_ACCOUNT_SQL,
                crate::db_params![keys.tenant, keys.localpart],
            )?
            .is_some()
            || tx
                .query_one(RECIPIENT_NATIVE_SQL, crate::db_params![keys.jid])?
                .is_some();
        if !held {
            return Ok(RecipientAssertion::Unknown);
        }
        Ok(recipient_assertion(
            tx.query_one(RECIPIENT_RETIRED_SQL, crate::db_params![keys.ledger])?
                .is_some(),
        ))
    }
}

const RECIPIENT_ACCOUNT_SQL: &str = "SELECT 1 FROM users WHERE tenant_id = ? AND localpart_key = ?";
const RECIPIENT_NATIVE_SQL: &str = "SELECT 1 FROM native_users WHERE jid_key = ?";
const RECIPIENT_RETIRED_SQL: &str = "SELECT 1 FROM retired_account_jids WHERE jid_key = ?";

/// The keys the account, native and retirement-ledger rows of a recipient
/// are read by.
struct RecipientKeys {
    tenant: String,
    localpart: String,
    jid: String,
    ledger: String,
}

/// The keys of `recipient`, or `None` when it is no account this deployment
/// could hold: not at a served domain, or without lookup or ledger keys.
fn recipient_keys(recipient: &BareJid, served: &ServedAccountDomains) -> Option<RecipientKeys> {
    if served.home_of(recipient) != SubjectHome::Served {
        return None;
    }
    let keys = crate::auth::directory::account_lookup_keys(recipient, recipient.domain().as_str())?;
    let ledger = crate::auth::retirement::retirement_key_of(recipient)?;
    Some(RecipientKeys {
        tenant: keys.tenant,
        localpart: keys.localpart,
        jid: keys.jid,
        ledger,
    })
}

/// A held account is the recipient unless the ledger retired its JID.
fn recipient_assertion(retired: bool) -> RecipientAssertion {
    if retired {
        RecipientAssertion::Unknown
    } else {
        RecipientAssertion::Asserted
    }
}

#[cfg(test)]
mod tests {
    use waddle_xmpp::identity::CanonicalDomain;

    use super::*;
    use crate::ingress::test_support::IngressFixture;

    /// The fixture's account is `romeo@example.com`. A remote sender's
    /// message to `romeo@other.test`, a second tenant of the same server,
    /// is to nobody: the same localpart at another tenant is another
    /// account, which `other.test` has not registered.
    async fn recipient_is_asserted_in_its_own_tenant_only(f: IngressFixture) {
        let served = ServedAccountDomains::new([
            CanonicalDomain::parse_canonical("example.com").expect("domain"),
            CanonicalDomain::parse_canonical("other.test").expect("domain"),
        ]);
        let own: BareJid = "romeo@example.com".parse().expect("jid");
        let other: BareJid = "romeo@other.test".parse().expect("jid");
        let mut tx = f.uow.begin().await.expect("begin");
        assert_eq!(
            RemoteRecipientRepository::assert_recipient(&mut tx, &own, &served)
                .await
                .expect("assert own"),
            RecipientAssertion::Asserted
        );
        assert_eq!(
            RemoteRecipientRepository::assert_recipient(&mut tx, &other, &served)
                .await
                .expect("assert other"),
            RecipientAssertion::Unknown,
            "romeo@example.com must not answer for romeo@other.test"
        );
        tx.commit().await.expect("read-only commit");

        f.execute(
            "INSERT INTO users (jid, username, xmpp_localpart, localpart_key, tenant_id, created_at, updated_at) \
             VALUES ('romeo@other.test', 'romeo', 'romeo', 'romeo', 'other.test', 'now', 'now')",
            (),
        )
        .await;
        let mut tx = f.uow.begin().await.expect("begin");
        assert_eq!(
            RemoteRecipientRepository::assert_recipient(&mut tx, &other, &served)
                .await
                .expect("assert other"),
            RecipientAssertion::Asserted
        );
        tx.commit().await.expect("read-only commit");
        f.close().await;
    }

    #[tokio::test]
    async fn recipient_is_asserted_in_its_own_tenant_only_sqlite() {
        recipient_is_asserted_in_its_own_tenant_only(IngressFixture::sqlite().await).await;
    }
}
