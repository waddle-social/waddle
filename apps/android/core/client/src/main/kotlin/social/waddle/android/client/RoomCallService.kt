package social.waddle.android.client

/** A room's own deployment has answered: [mixerJid] serves its group calls, or `null` when it offers none. */
data class RoomCallService(val mixerJid: String?)
