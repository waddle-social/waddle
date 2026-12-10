//! Read-clear push: tells push-only devices that a conversation was read
//! elsewhere, so they can remove its banner and correct the app badge.
//!
//! Before a banner push is handed to a provider, a mark is kept per device
//! and conversation (or thread) with the highest `seq` sent: the message's
//! position in the conversation archive. When the account reads the
//! conversation through position `P`, the devices whose mark is at or below
//! `P` are told so, and those marks are dropped; a banner for a later
//! message keeps its mark and stays. Nothing here carries message content:
//!
//! - Web Push and FCM get the encrypted v1 [`PushEnvelope`] with
//!   `class: "read"`, no `item`, and `seq` = `P`. Apple's Web Push service is
//!   never contacted: Safari requires every push to show a notification and
//!   revokes a subscription that receives silent ones.
//! - APNs gets a background push (`content-available`) whose `waddle` object
//!   names the conversation, `seq` and the account's unread total.
//!
//! A read-clear replaces a queued older one for the same conversation and
//! thread (Web Push `Topic`, `apns-collapse-id`): read positions only move
//! forward, so the newer one covers it.
//!
//! The envelope is operational transport to the account's own devices, not
//! an XMPP wire shape: XEP-0357 ends at the push service, and the envelope
//! is not advertised as any XEP feature.

use std::time::Duration;

use jid::BareJid;
use url::Url;
use waddle_db::WriteTransaction;
use waddle_xmpp::push::apns::{ApnsCollapseId, ApnsReadPayload, ApnsReadPayloadFields};
use waddle_xmpp::push::envelope::{push_topic_for, PushClass, PushEnvelope};
use waddle_xmpp::push::vapid::{aud_for, vapid_k_header};
use waddle_xmpp::push::{encrypt, WebPushRequest};
use waddle_xmpp::XmppError;

use super::apns_dispatch::send_apns_read_clear;
use super::commands::PushDeviceEnvironment;
use super::dispatch::{SealedActiveDevice, WebPushTarget};
use super::fcm_dispatch::send_fcm_read_clear;
use super::store::{database_error, write_committed, DatabasePushServiceStore};
use super::PushDevicePlatform;

/// `PushEnvelope.class` of a read-clear message.
const READ_CLASS: &str = "read";

/// Whether `endpoint` is Apple's Web Push service, which forbids pushes
/// that show no notification.
fn is_apple_web_push(endpoint: &Url) -> bool {
    endpoint
        .host_str()
        .is_some_and(|host| host == "push.apple.com" || host.ends_with(".push.apple.com"))
}

/// A device holding a banner, with the node it registered on.
struct BanneredDevice {
    device: SealedActiveDevice,
    node: String,
    app_id: String,
}

/// Take the account's banner marks for the conversation that the read
/// position `read_through` covers, and return their active devices. A mark
/// without a position is always covered, as is every mark when the read
/// position is unknown.
fn take_bannered_devices_in_write(
    tx: &mut WriteTransaction<'_, '_>,
    owner: &str,
    conversation: &str,
    thread: &str,
    read_through: Option<i64>,
) -> Result<Vec<BanneredDevice>, XmppError> {
    let mut rows = tx
        .query(
            "DELETE FROM push_banner_marks \
             WHERE owner_bare_jid = ? AND conversation = ? AND thread = ? \
               AND (seq IS NULL OR ? IS NULL OR seq <= ?) \
             RETURNING node, device_id",
            crate::db_params![owner, conversation, thread, read_through, read_through],
        )
        .map_err(database_error)?;
    let mut marks = Vec::new();
    while let Some(row) = rows.next_row() {
        marks.push((
            row.get::<String>(0).map_err(database_error)?,
            row.get::<String>(1).map_err(database_error)?,
        ));
    }
    drop(rows);
    let mut devices = Vec::new();
    for (node, device_id) in marks {
        let mut rows = tx
            .query(
                "SELECT d.platform, d.environment, d.provider_endpoint, d.provider_token, \
                        d.provider_key_material, d.provider_auth, n.app_id \
                 FROM push_devices d JOIN push_nodes n ON n.node = d.node \
                 WHERE d.node = ? AND d.device_id = ? AND d.status = 'active' \
                   AND n.owner_bare_jid = ?",
                crate::db_params![node.as_str(), device_id.as_str(), owner],
            )
            .map_err(database_error)?;
        let Some(row) = rows.next_row() else {
            continue;
        };
        devices.push(BanneredDevice {
            device: SealedActiveDevice {
                device_id,
                platform: PushDevicePlatform::parse(
                    &row.get::<String>(0).map_err(database_error)?,
                )?,
                environment: PushDeviceEnvironment::from_wire_str(
                    &row.get::<String>(1).map_err(database_error)?,
                ),
                sealed_endpoint: row.get(2).map_err(database_error)?,
                sealed_provider_token: row.get(3).map_err(database_error)?,
                sealed_key_material: row.get(4).map_err(database_error)?,
                sealed_provider_auth: row.get(5).map_err(database_error)?,
            },
            app_id: row.get(6).map_err(database_error)?,
            node,
        });
    }
    Ok(devices)
}

impl DatabasePushServiceStore {
    /// Remember, before the banner is handed to any provider, that each of
    /// `device_ids` on `node` is being sent a banner for `conversation` (or
    /// its `thread`) at archive position `seq`. Written first so a read that
    /// races the send still finds the mark; a send that then fails only
    /// costs one unneeded read-clear.
    pub(super) async fn mark_banners(
        &self,
        owner: &BareJid,
        node: &str,
        device_ids: Vec<String>,
        conversation: &BareJid,
        thread: Option<&str>,
        seq: Option<u64>,
    ) -> Result<(), XmppError> {
        let (owner, node, conversation, thread) = (
            owner.to_string(),
            node.to_owned(),
            conversation.to_string(),
            thread.unwrap_or_default().to_owned(),
        );
        let seq = seq.and_then(|seq| i64::try_from(seq).ok());
        write_committed(&self.db, move |tx| {
            for device_id in &device_ids {
                tx.execute(
                    "INSERT INTO push_banner_marks \
                         (owner_bare_jid, conversation, thread, node, device_id, seq) \
                     VALUES (?, ?, ?, ?, ?, ?) \
                     ON CONFLICT (owner_bare_jid, conversation, thread, node, device_id) \
                     DO UPDATE SET seq = CASE \
                         WHEN excluded.seq IS NULL THEN push_banner_marks.seq \
                         WHEN push_banner_marks.seq IS NULL \
                              OR push_banner_marks.seq < excluded.seq THEN excluded.seq \
                         ELSE push_banner_marks.seq END",
                    crate::db_params![
                        owner.as_str(),
                        conversation.as_str(),
                        thread.as_str(),
                        node.as_str(),
                        device_id.as_str(),
                        seq
                    ],
                )
                .map_err(database_error)?;
            }
            Ok(())
        })
        .await
    }

    /// Whether any device holds a banner for the conversation: one indexed
    /// read, so a read of a conversation that never pushed opens no write
    /// transaction.
    pub async fn banner_outstanding(
        &self,
        recipient: &BareJid,
        conversation: &BareJid,
        thread: Option<&str>,
    ) -> Result<bool, XmppError> {
        let mut rows = self
            .query(
                "SELECT 1 FROM push_banner_marks \
                 WHERE owner_bare_jid = ? AND conversation = ? AND thread = ? LIMIT 1",
                crate::db_params![
                    recipient.to_string(),
                    conversation.to_string(),
                    thread.unwrap_or_default().to_owned()
                ],
            )
            .await?;
        Ok(rows.next().await.map_err(database_error)?.is_some())
    }

    /// Tell the devices holding a banner for `conversation` (or its `thread`)
    /// at or below `read_through` that `recipient` has read it; `None` means
    /// the read position is unknown and clears every banner. Returns how many
    /// devices a provider accepted the message for.
    ///
    /// ponytail: best effort, one try and no retry job; the marks are taken
    /// before the send, so a failed send leaves the banner until the app next
    /// opens.
    pub async fn send_read_clear(
        &self,
        recipient: &BareJid,
        conversation: &BareJid,
        thread: Option<&str>,
        read_through: Option<u64>,
    ) -> Result<usize, XmppError> {
        if !self
            .banner_outstanding(recipient, conversation, thread)
            .await?
        {
            return Ok(0);
        }
        let providers = self.push_providers_for(recipient).await;
        if !self.any_provider_ready(&providers) {
            return Ok(0);
        }
        let recipient_str = recipient.to_string();
        let conversation_str = conversation.to_string();
        let thread_key = thread.unwrap_or_default();
        let devices = {
            let (owner, conversation, thread) = (
                recipient_str.clone(),
                conversation_str.clone(),
                thread_key.to_owned(),
            );
            let read_through = read_through.map(|seq| i64::try_from(seq).unwrap_or(i64::MAX));
            write_committed(&self.db, move |tx| {
                take_bannered_devices_in_write(tx, &owner, &conversation, &thread, read_through)
            })
            .await?
        };
        if devices.is_empty() {
            return Ok(0);
        }
        let unread = match self.inbox_storage.as_ref() {
            Some(inbox) => inbox.total_unread(recipient).await.ok(),
            None => None,
        };
        let class = PushClass::Read;
        let envelope = PushEnvelope::new(
            READ_CLASS,
            &conversation_str,
            thread,
            "",
            unread,
            &recipient_str,
        )
        .with_seq(read_through)
        .to_plaintext();
        let web = match (self.vapid_signer.as_ref(), self.web_push_sender.as_ref()) {
            (Some(signer), Some(sender)) => self
                .vapid_sub_for(recipient)
                .map(|sub| (signer, sender, sub)),
            _ => None,
        };
        // One coalescing key per conversation and thread. No JID contains
        // NUL, so the pair is unambiguous.
        let topic = push_topic_for(
            class,
            &recipient_str,
            &format!("{conversation_str}\0{thread_key}"),
        );
        let collapse_id = ApnsCollapseId::try_new(topic.as_str());
        let mut contacted = 0;
        for BanneredDevice {
            device,
            node,
            app_id,
        } in devices
        {
            let accepted = match device.platform {
                PushDevicePlatform::Web => {
                    let Some((signer, sender, sub)) = web.as_ref() else {
                        continue;
                    };
                    let Ok(target) = WebPushTarget::try_from_sealed(&device, &self.secrets) else {
                        continue;
                    };
                    if is_apple_web_push(&target.endpoint) {
                        continue;
                    }
                    let (Ok(payload), Ok(aud)) = (
                        encrypt::encrypt(&target.keys, &envelope, class.bucket_size()),
                        aud_for(&target.endpoint),
                    ) else {
                        continue;
                    };
                    let Ok(jwt) = signer.sign(&aud, sub) else {
                        continue;
                    };
                    sender
                        .send(WebPushRequest {
                            endpoint: &target.endpoint,
                            payload: &payload,
                            vapid_jwt: &jwt,
                            vapid_public_key_b64u: &vapid_k_header(&signer.current_public_key()),
                            topic: Some(&topic),
                            ttl: class.ttl(),
                            urgency: class.urgency(),
                        })
                        .await;
                    true
                }
                PushDevicePlatform::Apns => {
                    let (Some(provider), Ok(payload)) = (
                        providers.apns.as_ref(),
                        ApnsReadPayload::new(ApnsReadPayloadFields {
                            conversation: &conversation_str,
                            thread,
                            node: &node,
                            unread,
                            seq: read_through,
                        })
                        .encode(),
                    ) else {
                        continue;
                    };
                    send_apns_read_clear(
                        &device,
                        &payload,
                        &app_id,
                        Duration::from_secs(u64::from(class.ttl())),
                        collapse_id.as_ref(),
                        provider,
                        &self.secrets,
                    )
                    .await
                }
                PushDevicePlatform::Fcm => {
                    let Some(provider) = providers.fcm.as_ref() else {
                        continue;
                    };
                    send_fcm_read_clear(&device, &envelope, &app_id, class, provider, &self.secrets)
                        .await
                }
            };
            contacted += usize::from(accepted);
        }
        Ok(contacted)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn apple_web_push_hosts_are_recognised() {
        for (endpoint, apple) in [
            ("https://web.push.apple.com/abc", true),
            ("https://push.apple.com/abc", true),
            ("https://fcm.googleapis.com/fcm/send/abc", false),
            ("https://notpush.apple.com.example/abc", false),
        ] {
            let url = Url::parse(endpoint).expect("url");
            assert_eq!(is_apple_web_push(&url), apple, "{endpoint}");
        }
    }
}
