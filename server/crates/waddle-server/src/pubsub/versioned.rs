//! Host-only ordering of XEP-0357 backing items. This projection metadata is
//! deliberately independent of canonical delivery receipts and of item lifetime.
use crate::db::DatabaseError;
use jid::BareJid;
use waddle_xmpp::pubsub::{
    PubSubItem, PublicationError, PublicationFingerprint, PublicationNode, PublicationVersion,
    PublishResult, VersionedPublishResult,
};
use waddle_xmpp::XmppError;

use super::DatabasePubSubStorage;

fn storage(error: DatabaseError) -> PublicationError {
    PublicationError::Storage(XmppError::internal(error.to_string()))
}

/// A versioned publication's writer-command failure.
struct PublishWriteError(PublicationError);

impl From<DatabaseError> for PublishWriteError {
    fn from(error: DatabaseError) -> Self {
        Self(storage(error))
    }
}

impl From<PublicationError> for PublishWriteError {
    fn from(error: PublicationError) -> Self {
        Self(error)
    }
}

/// How a versioned push publication ended inside its transaction.
enum Stamped {
    /// The stamp was superseded or already applied; nothing else was written.
    Settled(VersionedPublishResult),
    /// The stamp and the item were written, evicting these item ids.
    Applied(Vec<String>),
}

const STAMP_PUBLICATION_SQL: &str = "INSERT INTO pubsub_push_publications \
     (service_jid, node_name, revision, job_token, payload_hash) \
     VALUES (?, ?, ?, ?, ?) \
     ON CONFLICT(service_jid, node_name) DO UPDATE SET \
       revision = excluded.revision, job_token = excluded.job_token, \
       payload_hash = excluded.payload_hash \
     WHERE pubsub_push_publications.revision < excluded.revision";

const PUBLICATION_STAMP_SQL: &str = "SELECT revision, job_token, payload_hash \
     FROM pubsub_push_publications WHERE service_jid = ? AND node_name = ?";

const PUBLISH_PUSH_ITEM_SQL: &str = "INSERT INTO pubsub_items \
     (owner_jid, node_name, item_id, payload_xml, publisher_jid, published_at_ms) \
     VALUES (?, ?, ?, ?, ?, ?) \
     ON CONFLICT(owner_jid, node_name, item_id) DO UPDATE SET \
       seq = ?, payload_xml = excluded.payload_xml, \
       publisher_jid = excluded.publisher_jid, published_at_ms = excluded.published_at_ms";

impl DatabasePubSubStorage {
    pub(super) async fn publish_push_item_versioned_impl(
        &self,
        service: &BareJid,
        publisher: &BareJid,
        node: &PublicationNode,
        item: &PubSubItem,
        version: PublicationVersion,
    ) -> Result<VersionedPublishResult, PublicationError> {
        let fingerprint = PublicationFingerprint::of(item, publisher)?;
        let payload_hash = hex::encode(fingerprint.to_storage_bytes());
        let item_id = item
            .id
            .as_ref()
            .filter(|id| !id.trim().is_empty())
            .ok_or(PublicationError::InvalidPublication)?;
        let payload = item
            .payload
            .as_ref()
            .filter(|payload| {
                payload.name() == "notification"
                    && payload.ns() == waddle_xmpp::xep::xep0357::NS_PUSH
            })
            .ok_or(PublicationError::InvalidPublication)?;
        let config = self
            .get_node_impl(service, node.as_str())
            .await?
            .ok_or_else(|| {
                XmppError::item_not_found(Some("Push backing node does not exist".to_owned()))
            })?
            .config;
        let payload_xml = String::from(payload);
        let revision =
            i64::try_from(version.revision()).map_err(|_| PublicationError::InvalidPublication)?;
        let token = version.job_token().to_string();
        let service_key = service.to_string();
        let publisher = publisher.to_string();
        let (service, node_key, max_items) =
            (service.clone(), node.as_str().to_owned(), config.max_items);
        let command_item_id = item_id.clone();
        let evicted_item_ids = self
            .db
            .write(move |tx| {
                // This conditional upsert is the first write and takes PostgreSQL's
                // conflicting row lock (SQLite already owns its writer lock). A newer
                // publication cannot commit its payload between this stamp and ours.
                let applied = tx.execute(
                    STAMP_PUBLICATION_SQL,
                    crate::db_params![
                        service_key.clone(),
                        node_key.as_str(),
                        revision,
                        token.clone(),
                        payload_hash.clone()
                    ],
                )?;
                if applied == 0 {
                    let row = tx
                        .query_one(
                            PUBLICATION_STAMP_SQL,
                            crate::db_params![service_key.clone(), node_key.as_str()],
                        )?
                        .ok_or(PublicationError::IntegrityConflict)?;
                    let previous: i64 = row.get(0)?;
                    if previous > revision {
                        return Ok(Stamped::Settled(VersionedPublishResult::Superseded));
                    }
                    let previous_token: String = row.get(1)?;
                    let previous_hash: String = row.get(2)?;
                    if previous != revision
                        || previous_token != token
                        || previous_hash != payload_hash
                    {
                        return Err(PublicationError::IntegrityConflict.into());
                    }
                    return Ok(Stamped::Settled(VersionedPublishResult::AlreadyApplied));
                }
                let next_seq = waddle_db::pubsub_items::next_item_seq_in_write(tx)?;
                tx.execute(
                    PUBLISH_PUSH_ITEM_SQL,
                    crate::db_params![
                        service_key.clone(),
                        node_key.as_str(),
                        command_item_id,
                        payload_xml,
                        publisher,
                        crate::time::now_ms(),
                        next_seq
                    ],
                )?;
                let evicted = waddle_db::pubsub_items::enforce_max_items_in_write(
                    tx, &service, &node_key, max_items,
                )?;
                Ok(Stamped::Applied(evicted))
            })
            .await
            .map_err(|PublishWriteError(error)| error)?;
        let evicted_item_ids = match evicted_item_ids {
            Stamped::Settled(result) => return Ok(result),
            Stamped::Applied(evicted_item_ids) => evicted_item_ids,
        };
        Ok(VersionedPublishResult::Applied(PublishResult {
            item_id: item_id.clone(),
            node_created: false,
            evicted_item_ids,
        }))
    }
}
