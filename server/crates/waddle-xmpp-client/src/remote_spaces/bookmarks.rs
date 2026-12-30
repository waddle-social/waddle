//! The user's own XEP-0402 bookmarks and XEP-0045 presence for the rooms
//! they took from a remote server.

use std::collections::HashMap;

use jid::BareJid;
use minidom::Element;

use crate::discovery::ids::next_id;
use crate::discovery::CLIENT_NS;
use crate::error::{ClientError, ClientResult, STANZA_CONDITION_ITEM_NOT_FOUND};
use crate::messaging::build_muc_join_presence;
use crate::pep::NS_BOOKMARKS;
use crate::pubsub::build_pubsub_retract_iq;
use crate::push::CommandDriver;
use crate::xep::xep0402::{
    build_fetch_bookmarks_iq, build_publish_bookmark_iq, parse_bookmarks_response, BookmarkItem,
};

use super::driver::RemoteSpaceDriver;

const STANZA_CONDITION_UNEXPECTED_REQUEST: &str = "unexpected-request";

/// The account's bookmarks, read when first needed and then kept in step
/// with each write, so a bulk add costs one read.
#[derive(Default)]
pub(super) struct BookmarkBook {
    items: Option<HashMap<BareJid, BookmarkItem>>,
    /// The account's server was seen to honour publish-options. Only a
    /// definite yes is kept, so a failed or negative answer is asked again.
    private_storage_ok: bool,
}

impl BookmarkBook {
    /// Read the account's bookmarks once. An account that never published
    /// one has no node, which is an empty book.
    async fn items<D: CommandDriver>(
        &mut self,
        driver: &D,
    ) -> ClientResult<&mut HashMap<BareJid, BookmarkItem>> {
        if self.items.is_none() {
            let iq = build_fetch_bookmarks_iq(&format!("bookmarks-{}", next_id()));
            let items = match driver.send_iq(iq).await {
                Ok(reply) => parse_bookmarks_response(&reply),
                Err(error) if is_item_not_found(&error) => Vec::new(),
                Err(error) => return Err(error),
            };
            self.items = Some(
                items
                    .into_iter()
                    .map(|item| (item.jid.clone(), item))
                    .collect(),
            );
        }
        Ok(self.items.get_or_insert_with(HashMap::new))
    }

    pub(super) async fn contains<D: CommandDriver>(
        &mut self,
        driver: &D,
        room: &BareJid,
    ) -> ClientResult<bool> {
        Ok(self.items(driver).await?.contains_key(room))
    }

    /// Every bookmarked room.
    pub(super) async fn rooms<D: CommandDriver>(
        &mut self,
        driver: &D,
    ) -> ClientResult<Vec<BareJid>> {
        Ok(self.items(driver).await?.keys().cloned().collect())
    }

    /// The nick the account's bookmark for `room` carries, if any.
    pub(super) async fn nick<D: CommandDriver>(
        &mut self,
        driver: &D,
        room: &BareJid,
    ) -> ClientResult<Option<String>> {
        Ok(self
            .items(driver)
            .await?
            .get(room)
            .and_then(|item| item.nick.clone()))
    }

    /// Save the bookmark for `room` with autojoin on. What the account's
    /// other clients stored with it (nick, password, extensions such as
    /// notification settings) is kept, and so is its name unless one is given.
    pub(super) async fn save_autojoin<D: CommandDriver>(
        &mut self,
        driver: &D,
        room: &BareJid,
        name: Option<&str>,
    ) -> ClientResult<()> {
        let mut item = self
            .items(driver)
            .await?
            .get(room)
            .cloned()
            .unwrap_or(BookmarkItem {
                jid: room.clone(),
                name: None,
                autojoin: false,
                nick: None,
                password: None,
                extensions: Vec::new(),
            });
        item.autojoin = true;
        if let Some(name) = name {
            item.name = Some(name.to_owned());
        }
        self.publish(driver, item).await
    }

    /// Change the name of a bookmark that exists, keeping everything else.
    /// Does nothing for a room the user has no bookmark for.
    pub(super) async fn rename<D: CommandDriver>(
        &mut self,
        driver: &D,
        room: &BareJid,
        name: Option<&str>,
    ) -> ClientResult<()> {
        let Some(mut item) = self.items(driver).await?.get(room).cloned() else {
            return Ok(());
        };
        item.name = name.map(str::to_owned);
        self.publish(driver, item).await
    }

    /// XEP-0223: a bookmark holds the room nickname and password, so it is
    /// written only where the account's server advertises PEP and
    /// publish-options (XEP-0223 §5, §6). Asked of the account itself with no
    /// `to`, the equivalent of XEP-0163 §6.1's own-bare-JID query.
    pub(super) async fn require_private_storage<D: CommandDriver>(
        &mut self,
        driver: &D,
    ) -> ClientResult<()> {
        if self.private_storage_ok {
            return Ok(());
        }
        let honoured = crate::private_storage::account_stores_private_data(driver).await?;
        if !honoured {
            return Err(ClientError::StanzaError(crate::error::StanzaError {
                error_type: crate::error::StanzaErrorType::Cancel,
                condition: "feature-not-implemented".to_owned(),
                text: Some("server does not advertise PEP with pubsub#publish-options".to_owned()),
                application_condition: None,
            }));
        }
        self.private_storage_ok = true;
        Ok(())
    }

    async fn publish<D: CommandDriver>(
        &mut self,
        driver: &D,
        item: BookmarkItem,
    ) -> ClientResult<()> {
        self.require_private_storage(driver).await?;
        let iq = build_publish_bookmark_iq(&item, &format!("bookmark-{}", next_id()));
        driver.send_iq(iq).await?;
        self.items
            .get_or_insert_with(HashMap::new)
            .insert(item.jid.clone(), item);
        Ok(())
    }

    /// Delete the bookmark for `room`. One that is not there is already gone.
    pub(super) async fn remove<D: CommandDriver>(
        &mut self,
        driver: &D,
        room: &BareJid,
    ) -> ClientResult<()> {
        let iq = build_pubsub_retract_iq(
            &format!("bookmark-retract-{}", next_id()),
            None,
            NS_BOOKMARKS,
            &room.to_string(),
        );
        match driver.send_iq(iq).await {
            Ok(_) => {}
            Err(error) if is_item_not_found(&error) => {}
            Err(error) => return Err(error),
        }
        if let Some(items) = self.items.as_mut() {
            items.remove(room);
        }
        Ok(())
    }
}

/// An unsubscribe that found no subscription (XEP-0060 §6.2.3.2 answers
/// `unexpected-request` with `<not-subscribed/>`, or the node is gone) leaves
/// nothing behind, so it counts as done.
pub(super) fn is_no_subscription_left(error: &ClientError) -> bool {
    is_item_not_found(error)
        || matches!(
            error,
            ClientError::StanzaError(stanza) if stanza.condition == STANZA_CONDITION_UNEXPECTED_REQUEST
        )
}

pub(super) fn is_item_not_found(error: &ClientError) -> bool {
    matches!(
        error,
        ClientError::StanzaError(stanza) if stanza.condition == STANZA_CONDITION_ITEM_NOT_FOUND
    )
}

/// Ask the room's host to seat the account (XEP-0045 §7.2). The answer
/// arrives later as the room's presence; the host decides.
pub(super) async fn send_join<D: RemoteSpaceDriver>(
    driver: &D,
    room: &BareJid,
    nick: &str,
) -> ClientResult<()> {
    driver
        .send_stanza(build_muc_join_presence(room, nick)?)
        .await
}

/// End the account's occupancy of `room` (XEP-0045 §7.14).
pub(super) async fn send_leave<D: RemoteSpaceDriver>(
    driver: &D,
    room: &BareJid,
    nick: &str,
) -> ClientResult<()> {
    let occupant = room
        .with_resource_str(nick)
        .map_err(|error| waddle_xmpp_core::CoreError::bad_request(Some(error.to_string())))?;
    driver
        .send_stanza(
            Element::builder("presence", CLIENT_NS)
                .attr(
                    minidom::rxml::xml_ncname!("to").to_owned(),
                    occupant.to_string(),
                )
                .attr(minidom::rxml::xml_ncname!("type").to_owned(), "unavailable")
                .build(),
        )
        .await
}
