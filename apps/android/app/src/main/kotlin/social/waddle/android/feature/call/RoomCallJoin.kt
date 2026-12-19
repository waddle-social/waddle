package social.waddle.android.feature.call

import social.waddle.android.client.XmppSessionManager
import social.waddle.client.ffi.WaddleCallMedia

/**
 * Start or join [roomJid]'s group call, already in the room: the
 * XEP-0272 presence must come after the MUC join. Resume-first (web
 * `tryResumeFirst`): a cached session from before a process death goes
 * straight back to active, otherwise the full §Joining flow runs. The
 * setup waits for seconds and shows itself through the call surface, so
 * run it on the application scope, not a screen's.
 *
 * [mixer] finds the room's own call service; a room whose deployment
 * advertises none opens without a call.
 */
internal suspend fun XmppSessionManager.startOrJoinRoomCall(
    roomJid: String,
    nick: String,
    video: Boolean,
    mixer: suspend () -> String? = { roomCallService(roomJid) },
) {
    val selfFullJid = ownFullJid()
    if (callStore.muc.resume(roomJid, nick, selfFullJid)) return
    callStore.muc.begin(
        roomJid = roomJid,
        media = WaddleCallMedia(audio = true, video = video),
        selfNick = nick,
        selfFullJid = selfFullJid,
        mixerJid = mixer() ?: return,
    )
}
