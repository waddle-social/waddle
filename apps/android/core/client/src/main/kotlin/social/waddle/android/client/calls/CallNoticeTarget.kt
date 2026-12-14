package social.waddle.android.client.calls

import social.waddle.client.ffi.WaddleMessage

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
        if (directSid != null) return matchesDirectEnd(message, from)
        if (!room.equals(from, ignoreCase = true)) return false
        return when (notice.code) {
            "muted-by-moderator" -> live && message.messageType == "normal"
            "removed-by-moderator" -> message.messageType == "normal"
            "call-ended-by-owner", "call-ended-by-operator" -> message.messageType == "groupchat"
            else -> false
        }
    }

    private fun matchesDirectEnd(message: WaddleMessage, from: String): Boolean {
        val notice = message.callNotice ?: return false
        if (notice.code != "call-ended-by-owner" && notice.code != "call-ended-by-operator") return false
        val initiator = notice.initiator ?: return false
        return message.messageType == "normal" && notice.sid == directSid &&
            from == initiator.substringAfter('@') && room == "$initiator::$directSid"
    }
}
