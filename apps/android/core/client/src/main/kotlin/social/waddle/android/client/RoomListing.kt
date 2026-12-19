package social.waddle.android.client

import social.waddle.client.ffi.WaddleChannel

/** The account's room list has been read: [channel] is the room in it, or `null` when it is not listed. */
data class RoomListing(val channel: WaddleChannel?)
