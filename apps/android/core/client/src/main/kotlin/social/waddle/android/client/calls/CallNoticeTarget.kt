package social.waddle.android.client.calls

import social.waddle.android.client.domainOfJid
import social.waddle.client.ffi.WaddleMessage

/** A service explanation stays out of chat even after the call has been dismissed. */
internal fun WaddleMessage.isDirectCallEndNotice(): Boolean {
    val notice = callNotice ?: return false
    if (notice.code != "call-ended-by-owner" && notice.code != "call-ended-by-operator") return false
    val service = domainOfJid(notice.initiator) ?: return false
    return messageType == "normal" && !notice.sid.isNullOrBlank() && from == service
}

/** A personal lock notice can explain this join, but never ends it on its own. */
internal fun CallState.MucPending.acceptsLockNotice(message: WaddleMessage, ownFullJid: String?): Boolean {
    val notice = message.callNotice ?: return false
    val device = fullJidIdentityKey(ownFullJid)
    return activePresencePublished && notice.code == "call-locked" && notice.sid == sid &&
        message.carbon == null && message.messageType == "normal" && roomJid.equals(message.from, ignoreCase = true) &&
        '/' in device && fullJidIdentityKey(message.to) == device && fullJidIdentityKey(selfFullJid) == device
}

/** Only addressing survives teardown, never the room credential. */
internal class CallNoticeTarget(call: CallState.Active) {
    private val device = fullJidIdentityKey(call.join.identity)
    private val room = if (call.kind == CallKind.MUC) call.peer else call.join.room
    private val directSid = call.sid.takeIf { call.kind == CallKind.DM }

    fun accepts(message: WaddleMessage, ownFullJid: String?, live: Boolean): Boolean {
        val notice = message.callNotice ?: return false
        if (message.carbon != null || '/' !in device || fullJidIdentityKey(message.to) != device) return false
        if (fullJidIdentityKey(ownFullJid) != device) return false
        val from = message.from?.takeUnless { '/' in it } ?: return false
        if (directSid != null) return matchesDirectEnd(message)
        if (!room.equals(from, ignoreCase = true)) return false
        return when (notice.code) {
            "muted-by-moderator" -> live && message.messageType == "normal"
            "removed-by-moderator" -> message.messageType == "normal"
            "call-ended-by-owner", "call-ended-by-operator" -> message.messageType == "groupchat"
            else -> false
        }
    }

    private fun matchesDirectEnd(message: WaddleMessage): Boolean {
        val notice = message.callNotice ?: return false
        return message.isDirectCallEndNotice() && notice.sid == directSid && room == "${notice.initiator}::$directSid"
    }
}
