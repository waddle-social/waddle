package social.waddle.android.feature.call

import kotlinx.coroutines.flow.MutableStateFlow
import social.waddle.client.ffi.WaddleCallMedia
import social.waddle.client.ffi.WaddleLiveKitJoin

/** A media plane the test drives: [connection] moves only as scripted after [connect]. */
internal class ScriptedCallMedia : CallMediaController {
    /** Where [connect] leaves the media. */
    var connectsTo: CallMediaConnection = CallMediaConnection.Connected

    /** The join tokens connected with, in order. */
    val joins = mutableListOf<WaddleLiveKitJoin>()
    val iceServersUsed = mutableListOf<List<IceServerConfig>>()

    override val connection = MutableStateFlow<CallMediaConnection>(CallMediaConnection.Idle)
    override val micEnabled = MutableStateFlow(false)
    override val cameraEnabled = MutableStateFlow(false)
    override val speakerOn = MutableStateFlow(false)
    override val remoteVideo = MutableStateFlow<VideoTrackHandle?>(null)
    override val localVideo = MutableStateFlow<VideoTrackHandle?>(null)
    override val remoteParticipantIdentities = MutableStateFlow<List<String>>(emptyList())
    override val viewerIdentities = MutableStateFlow<Set<String>>(emptySet())
    override val activeSpeakers = MutableStateFlow<Set<String>>(emptySet())

    override suspend fun connect(
        join: WaddleLiveKitJoin,
        media: WaddleCallMedia,
        iceServers: List<IceServerConfig>,
    ) {
        joins += join
        iceServersUsed += iceServers
        micEnabled.value = media.audio
        connection.value = connectsTo
    }

    override suspend fun disconnect() {
        micEnabled.value = false
        connection.value = CallMediaConnection.Idle
    }

    override suspend fun setMicEnabled(enabled: Boolean) {
        micEnabled.value = enabled
    }

    override suspend fun setCameraEnabled(enabled: Boolean) {
        cameraEnabled.value = enabled
    }

    override suspend fun flipCamera() = Unit

    override fun setSpeakerphone(on: Boolean) {
        speakerOn.value = on
    }
}
