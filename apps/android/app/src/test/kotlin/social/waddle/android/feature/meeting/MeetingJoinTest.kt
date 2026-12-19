package social.waddle.android.feature.meeting

import kotlinx.coroutines.ExperimentalCoroutinesApi
import kotlinx.coroutines.launch
import kotlinx.coroutines.test.runCurrent
import org.junit.Assert.assertEquals
import org.junit.Rule
import org.junit.Test
import social.waddle.android.client.FAKE_CALL_SERVICE
import social.waddle.android.client.calls.CallState
import social.waddle.android.client.testChannel
import social.waddle.client.ffi.WaddleCallMedia
import social.waddle.client.ffi.WaddleChannel
import social.waddle.client.ffi.WaddleClientEvent
import social.waddle.client.ffi.WaddleStanzaErrorType
import social.waddle.client.ffi.WaddleTopology
import kotlin.time.Duration.Companion.hours
import kotlin.time.Duration.Companion.minutes

/** From the meeting to its room and its call, and what is said when that fails. */
@OptIn(ExperimentalCoroutinesApi::class)
class MeetingJoinTest {
    @get:Rule
    val mainDispatcher = MainDispatcherRule()

    @Test
    fun `joining waits for the room to let us in, then opens it with an audio call`() = meetingTest { harness ->
        harness.showRunning()
        harness.viewModel.open(OpenMode.JOIN_CALL)
        runCurrent()
        assertEquals(OpenMode.JOIN_CALL, harness.state.opening)
        assertEquals(1, harness.joins())
        assertEquals("not in until the room says so", null, harness.state.opened)
        assertEquals(CallState.Idle, harness.call)

        harness.admit()
        assertEquals(OpenedRoom(ROOM, "Standup"), harness.state.opened)
        assertEquals(null, harness.state.opening)
        val call = harness.call as CallState.MucPending
        assertEquals(ROOM, call.roomJid)
        assertEquals(WaddleCallMedia(audio = true, video = false), call.media)

        harness.viewModel.onOpened()
        runCurrent()
        assertEquals("opened once", null, harness.state.opened)
    }

    @Test
    fun `opening the room places no call`() = meetingTest { harness ->
        harness.only(event(start = timed(3.hours)))
        harness.showConnected()
        harness.viewModel.open(OpenMode.ROOM_ONLY)
        runCurrent()
        harness.admit()
        assertEquals(OpenedRoom(ROOM, "Standup"), harness.state.opened)
        assertEquals(CallState.Idle, harness.call)
    }

    @Test
    fun `a call is only joined while the meeting is open`() = meetingTest { harness ->
        harness.only(event(start = timed(3.hours)))
        harness.showConnected()
        harness.viewModel.open(OpenMode.JOIN_CALL)
        runCurrent()
        assertEquals(0, harness.joins())
        assertEquals(null, harness.state.opening)
    }

    @Test
    fun `a members-only room says you are not invited, and nothing is joined`() = meetingTest { harness ->
        harness.showRunning()
        harness.viewModel.open(OpenMode.JOIN_CALL)
        runCurrent()
        harness.refuse("registration-required")
        assertEquals(MeetingProblem.NOT_INVITED, harness.state.problem)
        assertEquals(null, harness.state.opened)
        assertEquals(null, harness.state.opening)
        assertEquals(CallState.Idle, harness.call)
        assertEquals("nothing rejoins it", false, ROOM in harness.manager.roomStore.joinedRooms.value)

        // Added since: asking again gets in.
        harness.viewModel.open(OpenMode.JOIN_CALL)
        runCurrent()
        assertEquals("cleared while trying", null, harness.state.problem)
        assertEquals(2, harness.joins())
        harness.admit()
        assertEquals(OpenedRoom(ROOM, "Standup"), harness.state.opened)
    }

    @Test
    fun `each refusal has its own reason`() = meetingTest { harness ->
        harness.showRunning()
        val refusals = mapOf(
            "forbidden" to MeetingProblem.NO_ACCESS,
            "item-not-found" to MeetingProblem.ROOM_GONE,
            "conflict" to MeetingProblem.NICK_IN_USE,
            "service-unavailable" to MeetingProblem.ROOM_UNAVAILABLE,
            "remote-server-timeout" to MeetingProblem.FAILED,
        )
        refusals.forEach { (condition, problem) ->
            harness.viewModel.open(OpenMode.ROOM_ONLY)
            runCurrent()
            harness.refuse(condition, WaddleStanzaErrorType.CANCEL)
            assertEquals(condition, problem, harness.state.problem)
            assertEquals(condition, null, harness.state.opened)
        }
    }

    @Test
    fun `a room that asks for a password opens, so its prompt can, without a call`() = meetingTest { harness ->
        harness.showRunning()
        harness.viewModel.open(OpenMode.JOIN_CALL)
        runCurrent()
        harness.refuse("not-authorized")
        assertEquals(OpenedRoom(ROOM, "Standup"), harness.state.opened)
        assertEquals(CallState.Idle, harness.call)
    }

    @Test
    fun `a room that is gone is not made again by joining it`() = meetingTest { harness ->
        harness.showRunning()
        harness.viewModel.open(OpenMode.ROOM_ONLY)
        runCurrent()
        harness.admit(codes = listOf(110u, 201u))
        assertEquals(MeetingProblem.ROOM_GONE, harness.state.problem)
        assertEquals(listOf(ROOM to "icepuma"), harness.client.leaveRoomCalls.toList())
        assertEquals(null, harness.state.opened)
    }

    @Test
    fun `a room that does not answer is a failure, not a join`() = meetingTest { harness ->
        harness.showRunning()
        harness.viewModel.open(OpenMode.JOIN_CALL)
        harness.at(1.minutes)
        assertEquals(MeetingProblem.FAILED, harness.state.problem)
        assertEquals(CallState.Idle, harness.call)
    }

    @Test
    fun `a room elsewhere that is not in the list is never sent a join`() = meetingTest { harness ->
        val elsewhere = "lobby@muc.evil.example"
        harness.showRunning(room = elsewhere)
        harness.viewModel.open(OpenMode.JOIN_CALL)
        runCurrent()
        assertEquals(MeetingProblem.ROOM_NOT_LISTED, harness.state.problem)
        assertEquals(0, harness.joins(elsewhere))
    }

    @Test
    fun `a listed room elsewhere is joined, a group message never`() = meetingTest { harness ->
        val elsewhere = "lobby@muc.rawkode.example"
        val prepare = harness.factory.onCreate
        harness.factory.onCreate = {
            prepare(it)
            it.topology.result = WaddleTopology(
                spaces = emptyList(),
                channels = listOf(
                    testChannel(elsewhere, name = "Lobby", autojoin = false),
                    testChannel(ROOM, autojoin = false, isGroupDm = true),
                ),
            )
        }
        harness.showRunning(room = elsewhere)
        harness.viewModel.open(OpenMode.ROOM_ONLY)
        runCurrent()
        harness.admit(elsewhere)
        assertEquals("by its own name", OpenedRoom(elsewhere, "Lobby"), harness.state.opened)

        harness.viewModel.onOpened()
        harness.only(event(room = ROOM))
        harness.viewModel.retry()
        runCurrent()
        harness.viewModel.open(OpenMode.ROOM_ONLY)
        runCurrent()
        assertEquals(MeetingProblem.ROOM_NOT_LISTED, harness.state.problem)
        assertEquals(0, harness.joins(ROOM))
    }

    @Test
    fun `a room first listed once we are in opens under its own name`() = meetingTest { harness ->
        harness.showRunning()
        harness.viewModel.open(OpenMode.ROOM_ONLY)
        runCurrent()
        harness.list(testChannel(ROOM, name = "Planning"))
        harness.admit()
        assertEquals(OpenedRoom(ROOM, "Planning"), harness.state.opened)
    }

    @Test
    fun `another call is never replaced`() = meetingTest { harness ->
        harness.showRunning()
        assertEquals(MeetingCall.NONE, harness.state.call)
        backgroundScope.launch { harness.startCallIn("other@muc.waddle.test") }
        runCurrent()
        val ongoing = harness.call
        assertEquals(MeetingCall.ELSEWHERE, harness.state.call)

        harness.viewModel.open(OpenMode.JOIN_CALL)
        runCurrent()
        assertEquals(MeetingProblem.IN_ANOTHER_CALL, harness.state.problem)
        assertEquals("not even the room's door is knocked on", 0, harness.joins())
        assertEquals(ongoing, harness.call)
    }

    @Test
    fun `a call that begins while the room answers is kept too`() = meetingTest { harness ->
        harness.showRunning()
        harness.viewModel.open(OpenMode.JOIN_CALL)
        runCurrent()
        backgroundScope.launch { harness.startCallIn("other@muc.waddle.test") }
        runCurrent()
        val ongoing = harness.call
        harness.admit()
        assertEquals(MeetingProblem.IN_ANOTHER_CALL, harness.state.problem)
        assertEquals(null, harness.state.opened)
        assertEquals(ongoing, harness.call)
    }

    @Test
    fun `a call on another account is another call`() = meetingTest { harness ->
        harness.showRunning()
        harness.callOnAnotherAccount.value = true
        runCurrent()
        assertEquals(MeetingCall.ELSEWHERE, harness.state.call)
        harness.viewModel.open(OpenMode.JOIN_CALL)
        runCurrent()
        assertEquals(MeetingProblem.IN_ANOTHER_CALL, harness.state.problem)
        assertEquals(0, harness.joins())

        harness.callOnAnotherAccount.value = false
        runCurrent()
        assertEquals(MeetingCall.NONE, harness.state.call)
    }

    @Test
    fun `a call that begins on another account while the room answers is kept too`() = meetingTest { harness ->
        harness.showRunning()
        harness.viewModel.open(OpenMode.JOIN_CALL)
        runCurrent()
        harness.callOnAnotherAccount.value = true
        harness.admit()
        assertEquals(MeetingProblem.IN_ANOTHER_CALL, harness.state.problem)
        assertEquals(null, harness.state.opened)
        assertEquals(CallState.Idle, harness.call)
    }

    @Test
    fun `already in this meeting's call, joining just opens the room`() = meetingTest { harness ->
        harness.showRunning()
        backgroundScope.launch { harness.startCallIn(ROOM) }
        runCurrent()
        val ongoing = harness.call
        assertEquals(MeetingCall.HERE, harness.state.call)
        harness.viewModel.open(OpenMode.JOIN_CALL)
        runCurrent()
        harness.admit()
        assertEquals(OpenedRoom(ROOM, "Standup"), harness.state.opened)
        assertEquals(ongoing, harness.call)
    }

    @Test
    fun `a server that offers no calls is known without entering the room`() = meetingTest { harness ->
        harness.server { it.offerNoCalls() }
        harness.showRunning()
        assertEquals(MeetingCall.NOT_OFFERED, harness.state.call)
        assertEquals(0, harness.joins())

        harness.viewModel.open(OpenMode.ROOM_ONLY)
        runCurrent()
        harness.admit()
        assertEquals(OpenedRoom(ROOM, "Standup"), harness.state.opened)
    }

    /** As the server treats an event's own room: not listed, "item-not-found" to disco, and a join says why. */
    @Test
    fun `an uninvited person is told so, not that the room is gone or has no calls`() = meetingTest { harness ->
        harness.showRunning()
        assertEquals("not in the list", emptyList<WaddleChannel>(), harness.manager.roomStore.topology.value.channels)
        assertEquals("Join is offered", MeetingCall.NONE, harness.state.call)
        for (mode in OpenMode.entries) {
            harness.viewModel.open(mode)
            runCurrent()
            harness.refuse("registration-required")
            assertEquals(MeetingProblem.NOT_INVITED, harness.state.problem)
        }
        assertEquals(MeetingCall.NONE, harness.state.call)
    }

    @Test
    fun `a room elsewhere keeps its Join, for its server may just not have answered`() = meetingTest { harness ->
        val elsewhere = "lobby@muc.rawkode.example"
        harness.server {
            it.topology.result = WaddleTopology(emptyList(), listOf(testChannel(elsewhere, autojoin = false)))
            it.roomCallServiceFor = { null }
        }
        harness.showRunning(room = elsewhere)
        assertEquals("nobody is asked yet", 0, harness.client.roomCallServiceLookups.size)

        harness.viewModel.open(OpenMode.JOIN_CALL)
        runCurrent()
        harness.admit(elsewhere)
        assertEquals(MeetingProblem.CALLS_NOT_FOUND, harness.state.problem)
        assertEquals(MeetingCall.NONE, harness.state.call)

        // Asked once for each connection, so only the next one can find them.
        harness.client.roomCallServiceFor = { "calls.rawkode.example" }
        harness.viewModel.open(OpenMode.JOIN_CALL)
        runCurrent()
        assertEquals(MeetingProblem.CALLS_NOT_FOUND, harness.state.problem)

        harness.server { it.roomCallServiceFor = { "calls.rawkode.example" } }
        harness.factory.emit(WaddleClientEvent.Disconnected)
        runCurrent()
        harness.manager.requestReconnect()
        runCurrent()
        harness.connect()
        harness.admit(elsewhere)
        harness.viewModel.open(OpenMode.JOIN_CALL)
        runCurrent()
        assertEquals(elsewhere, (harness.call as CallState.MucPending).roomJid)
    }

    @Test
    fun `a failed look-up of the room's calls is not a room without them`() = meetingTest { harness ->
        harness.server { it.roomCallServiceFor = { error("no answer") } }
        harness.showRunning()
        assertEquals("still offered", MeetingCall.NONE, harness.state.call)
        harness.viewModel.open(OpenMode.JOIN_CALL)
        runCurrent()
        harness.admit()
        assertEquals(MeetingProblem.FAILED, harness.state.problem)
        assertEquals(CallState.Idle, harness.call)

        harness.client.roomCallServiceFor = { FAKE_CALL_SERVICE }
        harness.viewModel.open(OpenMode.JOIN_CALL)
        runCurrent()
        assertEquals("asked again", ROOM, (harness.call as CallState.MucPending).roomJid)
    }

    @Test
    fun `a room list that could not be read is a failure to retry, and the old one is kept`() = meetingTest { harness ->
        harness.server { it.topology.result = WaddleTopology(emptyList(), listOf(testChannel("general@$ROOMS"))) }
        harness.showRunning()
        // What the shared client answers when its discovery fails.
        harness.client.topology.result = WaddleTopology(emptyList(), emptyList(), bookmarksLoaded = false)
        harness.viewModel.open(OpenMode.JOIN_CALL)
        runCurrent()
        assertEquals(MeetingProblem.FAILED, harness.state.problem)
        assertEquals("the user may have left this room", 0, harness.joins())
        assertEquals(listOf("general@$ROOMS"), harness.manager.roomStore.topology.value.channels.map { it.roomJid })

        harness.list(testChannel(ROOM, name = "Planning"))
        harness.viewModel.open(OpenMode.JOIN_CALL)
        runCurrent()
        harness.admit()
        assertEquals(OpenedRoom(ROOM, "Planning"), harness.state.opened)
    }

    @Test
    fun `what is read on the way in does not replace the app's room list`() = meetingTest { harness ->
        val general = testChannel("general@$ROOMS")
        val quiet = testChannel(ROOM, autojoin = false)
        harness.server { it.topology.result = WaddleTopology(emptyList(), listOf(general, quiet)) }
        harness.showRunning()
        val held = harness.manager.roomStore.topology.value
        // The shared client leaves out what it could not read, and does not say so.
        harness.list(quiet.copy(hasLeft = true))
        harness.viewModel.open(OpenMode.JOIN_CALL)
        runCurrent()
        assertEquals(MeetingProblem.LEFT_ROOM, harness.state.problem)
        assertEquals(held, harness.manager.roomStore.topology.value)

        harness.list(quiet)
        harness.viewModel.open(OpenMode.JOIN_CALL)
        runCurrent()
        harness.admit()
        assertEquals(ROOM, harness.state.opened?.roomJid)
        assertEquals(held, harness.manager.roomStore.topology.value)
    }

    @Test
    fun `a room elsewhere that was added on another device is found`() = meetingTest { harness ->
        val elsewhere = "lobby@muc.rawkode.example"
        harness.showRunning(room = elsewhere)
        harness.list(testChannel(elsewhere, name = "Lobby"))
        harness.viewModel.open(OpenMode.ROOM_ONLY)
        runCurrent()
        harness.admit(elsewhere)
        assertEquals(OpenedRoom(elsewhere, "Lobby"), harness.state.opened)
    }

    @Test
    fun `a server found to offer no calls on the way in says so and the room can be opened`() = meetingTest { harness ->
        harness.server { it.roomCallServiceFor = { error("no answer") } }
        harness.showRunning()
        harness.viewModel.open(OpenMode.JOIN_CALL)
        runCurrent()
        harness.client.roomCallServiceFor = { null }
        harness.admit()
        assertEquals(MeetingProblem.NO_CALLS, harness.state.problem)
        assertEquals("no longer offered", MeetingCall.NOT_OFFERED, harness.state.call)
        assertEquals(null, harness.state.opened)

        harness.viewModel.open(OpenMode.ROOM_ONLY)
        runCurrent()
        assertEquals("already in the room", OpenedRoom(ROOM, "Standup"), harness.state.opened)
    }

    @Test
    fun `a join is dropped when the page is left`() = meetingTest { harness ->
        harness.showRunning()
        harness.viewModel.open(OpenMode.JOIN_CALL)
        runCurrent()
        harness.viewModel.cancelOpening()
        runCurrent()
        assertEquals(null, harness.state.opening)
        harness.admit()
        assertEquals(null, harness.state.opened)
        assertEquals("no microphone behind the user's back", CallState.Idle, harness.call)
    }

    @Test
    fun `a refusal after the page is left still leaves nothing to rejoin`() = meetingTest { harness ->
        harness.showRunning()
        harness.viewModel.open(OpenMode.JOIN_CALL)
        runCurrent()
        assertEquals(true, ROOM in harness.manager.roomStore.joinedRooms.value)
        harness.viewModel.cancelOpening()
        runCurrent()
        harness.refuse("registration-required")
        assertEquals(false, ROOM in harness.manager.roomStore.joinedRooms.value)
        assertEquals("nothing to say to nobody", null, harness.state.problem)
    }

    @Test
    fun `a room the user left is not joined behind their back`() = meetingTest { harness ->
        harness.showRunning()
        // Left on another device, after this one read the list.
        harness.list(testChannel(ROOM, autojoin = false).copy(hasLeft = true))
        for (mode in OpenMode.entries) {
            harness.viewModel.open(mode)
            runCurrent()
            assertEquals(MeetingProblem.LEFT_ROOM, harness.state.problem)
            assertEquals(null, harness.state.opened)
        }
        assertEquals(0, harness.joins())

        // Joined again from Browse rooms; this app does not write that to the bookmark.
        harness.manager.ensureRoomJoined(ROOM, "icepuma")
        harness.admit()
        harness.viewModel.open(OpenMode.JOIN_CALL)
        runCurrent()
        assertEquals(ROOM, harness.state.opened?.roomJid)
        assertEquals(ROOM, (harness.call as CallState.MucPending).roomJid)
    }

    /** Nothing is joined behind the user's back: this phone is in the room already. */
    @Test
    fun `a room left on another device opens while this phone is in it`() = meetingTest { harness ->
        harness.server { it.topology.result = WaddleTopology(emptyList(), listOf(testChannel(ROOM))) }
        harness.showRunning()
        harness.admit()
        assertEquals("joined with the connection", 1, harness.joins())

        harness.list(testChannel(ROOM, autojoin = false).copy(hasLeft = true))
        harness.viewModel.open(OpenMode.JOIN_CALL)
        runCurrent()
        assertEquals(ROOM, harness.state.opened?.roomJid)
        assertEquals(ROOM, (harness.call as CallState.MucPending).roomJid)
        assertEquals("no second join", 1, harness.joins())
    }

    @Test
    fun `the microphone is asked for once, and its answer joins once`() = meetingTest { harness ->
        harness.showRunning()
        assertEquals(true, harness.viewModel.askForMicrophone())
        assertEquals("a second tap", false, harness.viewModel.askForMicrophone())

        harness.viewModel.onMicrophoneAnswered()
        runCurrent()
        assertEquals(OpenMode.JOIN_CALL, harness.state.opening)
        assertEquals("under way", false, harness.viewModel.askForMicrophone())
        harness.refuse("service-unavailable")
        harness.viewModel.onMicrophoneAnswered()
        runCurrent()
        assertEquals("nobody asked", null, harness.state.opening)
        assertEquals(1, harness.joins())
        assertEquals("a new try", true, harness.viewModel.askForMicrophone())
    }

    @Test
    fun `an answer about the microphone after the page is gone joins nothing`() = meetingTest { harness ->
        harness.showRunning()
        harness.viewModel.askForMicrophone()
        harness.viewModel.forgetMicrophone()
        harness.viewModel.onMicrophoneAnswered()
        runCurrent()
        assertEquals(0, harness.joins())
        assertEquals("not stuck", true, harness.viewModel.askForMicrophone())
    }

    @Test
    fun `a second tap does not join twice`() = meetingTest { harness ->
        harness.showRunning()
        harness.viewModel.open(OpenMode.ROOM_ONLY)
        harness.viewModel.open(OpenMode.JOIN_CALL)
        runCurrent()
        assertEquals(OpenMode.ROOM_ONLY, harness.state.opening)
        harness.admit()
        assertEquals(CallState.Idle, harness.call)
    }
}
