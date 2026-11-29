use kameo::actor::ActorRef;
use tracing::{debug, warn};
use waddle_xmpp::XmppError;
use xmpp_parsers::minidom::Element;

use crate::db::actor::{DbActor, DbQueryOne};
use crate::db::{row_value, Value, ValueExt};
use crate::vcard::VCardStore;

pub(crate) async fn get_vcard(
    vcard_store: &VCardStore,
    jid: &jid::BareJid,
) -> Result<Option<Element>, XmppError> {
    debug!(jid = %jid, "Getting vCard");

    match vcard_store.get(jid).await {
        Ok(vcard) => Ok(vcard),
        Err(e) => {
            warn!(jid = %jid, error = %e, "Failed to get vCard");
            Err(XmppError::internal(format!("Database error: {}", e)))
        }
    }
}

pub(crate) async fn set_vcard(
    vcard_store: &VCardStore,
    jid: &jid::BareJid,
    vcard: &Element,
) -> Result<(), XmppError> {
    debug!(jid = %jid, "Setting vCard");

    match vcard_store.set(jid, vcard).await {
        Ok(()) => Ok(()),
        Err(e) => {
            warn!(jid = %jid, error = %e, "Failed to set vCard");
            Err(XmppError::internal(format!("Database error: {}", e)))
        }
    }
}

/// The identity-provider avatar URL of the account `jid`, read from its own
/// account row. The row is found by its bare JID, the primary key, so an
/// account of another tenant with the same localpart never lends its avatar.
pub(crate) async fn get_user_avatar_url(
    global_db_actor: &ActorRef<DbActor>,
    jid: &jid::BareJid,
) -> Result<Option<String>, XmppError> {
    if jid.node().is_none() {
        return Ok(None);
    }

    let row = global_db_actor
        .ask(DbQueryOne {
            sql: "SELECT avatar_url FROM users WHERE jid = ?".to_string(),
            params: vec![Value::from(jid.as_str())],
        })
        .await
        .map_err(|e| {
            warn!(jid = %jid, error = %e, "avatar_url query failed");
            XmppError::internal(format!("Database actor error: {}", e))
        })?;

    let Some(row) = row else {
        return Ok(None);
    };

    let url = row_value(&row, 0)
        .and_then(ValueExt::as_optional_string)
        .map_err(|e| {
            warn!(jid = %jid, error = %e, "avatar_url column decode failed");
            XmppError::internal(format!("Database error: {}", e))
        })?;

    Ok(url.filter(|s| !s.is_empty()))
}

#[cfg(test)]
mod tests {
    use kameo::actor::Spawn;

    use super::*;
    use crate::db::actor::DbExecute;
    use crate::db::{Database, MigrationRunner};

    /// `alice@b.test` never shows the avatar of `alice@a.test`: the URL is
    /// read from the requested account's own row.
    #[tokio::test]
    async fn avatar_url_is_read_from_the_accounts_own_tenant() {
        let db = Database::in_memory("avatar-url-tenants")
            .await
            .expect("in-memory database");
        MigrationRunner::single()
            .run(&db)
            .await
            .expect("run migrations");
        let actor = DbActor::spawn(DbActor::new(db));
        actor
            .ask(DbExecute {
                sql: "INSERT INTO users (jid, username, xmpp_localpart, localpart_key, avatar_url, \
                      tenant_id, created_at, updated_at) \
                      VALUES ('alice@a.test', 'alice', 'alice', 'alice', 'https://a.test/alice.png', \
                      'a.test', 'now', 'now')"
                    .to_string(),
                params: vec![],
            })
            .await
            .expect("seed alice@a.test");

        let own: jid::BareJid = "alice@a.test".parse().expect("jid");
        let other: jid::BareJid = "alice@b.test".parse().expect("jid");
        assert_eq!(
            get_user_avatar_url(&actor, &own).await.expect("lookup"),
            Some("https://a.test/alice.png".to_string())
        );
        assert_eq!(
            get_user_avatar_url(&actor, &other).await.expect("lookup"),
            None
        );
    }
}
