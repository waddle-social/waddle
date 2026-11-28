package social.waddle.android.client.store

import social.waddle.android.client.DisplayNames
import social.waddle.android.client.bareJid
import social.waddle.android.client.resourcepart

/**
 * How [item]'s author is shown ([DisplayNames]): the display name learned
 * for their real JID (the room row's stored [TimelineItem.authorJid], a
 * 1:1 row's sender), else the name stamped on the message itself, else the
 * room nick or 1:1 localpart. [groupchat] defaults to the row's own type; a
 * conversation that knows it is a room passes that. `null` when the row has
 * no sender.
 */
fun DisplayNames.authorLabelOf(item: TimelineItem, groupchat: Boolean = item.isGroupchatRow): String? {
    val from = item.from ?: return null
    val localpart = bareJid(from).substringBefore('@')
    val handle = if (groupchat) resourcepart(from) ?: localpart else localpart
    val jid = if (groupchat) item.authorJid else bareJid(from)
    return labelOf(jid, fallback = handle, stamped = item.senderDisplayName)
}

/** The row is room traffic (groupchat), not a 1:1 message. */
val TimelineItem.isGroupchatRow: Boolean
    get() = when (val source = source) {
        is TimelineSource.Live -> source.message.isMuc || source.message.messageType == "groupchat"
        is TimelineSource.Archived -> source.message.messageType == "groupchat"
    }
