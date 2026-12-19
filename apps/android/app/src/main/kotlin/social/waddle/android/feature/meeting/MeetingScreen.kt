package social.waddle.android.feature.meeting

import android.Manifest
import androidx.activity.compose.LocalActivity
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ColumnScope
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.widthIn
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.outlined.CloudOff
import androidx.compose.material.icons.outlined.EventBusy
import androidx.compose.material.icons.outlined.MeetingRoom
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.Scaffold
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.LiveRegionMode
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.heading
import androidx.compose.ui.semantics.liveRegion
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.unit.dp
import androidx.lifecycle.compose.LifecycleStartEffect
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import androidx.lifecycle.viewmodel.compose.viewModel
import social.waddle.android.LocalAppGraph
import social.waddle.android.R
import social.waddle.android.theme.Waddle
import social.waddle.android.ui.BackArrow
import social.waddle.android.ui.EmptyState
import social.waddle.android.ui.EmptyStateTone
import social.waddle.android.ui.WaddleTopBar
import social.waddle.android.ui.huddle.HuddleCard
import social.waddle.android.ui.huddle.Kicker
import social.waddle.android.ui.huddle.PillButton
import social.waddle.android.ui.huddle.PillTone

/** What a meeting link opens (web `MeetingLinkPage.vue`): the meeting, its room and its call. */
@Composable
fun MeetingScreen(
    eventId: String,
    onBack: () -> Unit,
    onOpenRoom: (roomJid: String, name: String) -> Unit,
    onOpenCalendar: () -> Unit,
    onBrowseRooms: () -> Unit,
) {
    val graph = LocalAppGraph.current
    val viewModel: MeetingViewModel = viewModel(factory = MeetingViewModel.factory(graph, eventId))
    val state by viewModel.state.collectAsStateWithLifecycle()
    val openRoom by rememberUpdatedState(onOpenRoom)
    LaunchedEffect(state.opened) {
        state.opened?.let {
            viewModel.onOpened()
            openRoom(it.roomJid, it.name)
        }
    }
    val activity = LocalActivity.current
    LifecycleStartEffect(viewModel) {
        onStopOrDispose {
            // A rotation keeps the page, and what it was opening.
            if (activity?.isChangingConfigurations != true) viewModel.cancelOpening()
        }
    }
    DisposableEffect(viewModel) {
        onDispose { if (activity?.isChangingConfigurations != true) viewModel.forgetMicrophone() }
    }
    val microphone = rememberLauncherForActivityResult(ActivityResultContracts.RequestPermission()) {
        viewModel.onMicrophoneAnswered()
    }
    MeetingContent(
        state = state,
        actions = MeetingActions(
            onBack = onBack,
            onJoin = { if (viewModel.askForMicrophone()) microphone.launch(Manifest.permission.RECORD_AUDIO) },
            onOpenRoom = { viewModel.open(OpenMode.ROOM_ONLY) },
            onOpenCalendar = onOpenCalendar,
            onBrowseRooms = onBrowseRooms,
            onRetry = viewModel::retry,
        ),
    )
}

internal class MeetingActions(
    val onBack: () -> Unit = {},
    val onJoin: () -> Unit = {},
    val onOpenRoom: () -> Unit = {},
    val onOpenCalendar: () -> Unit = {},
    val onBrowseRooms: () -> Unit = {},
    val onRetry: () -> Unit = {},
)

@Composable
internal fun MeetingContent(state: MeetingUiState, actions: MeetingActions) {
    Scaffold(
        topBar = {
            WaddleTopBar(
                title = { Text(stringResource(R.string.meeting_title)) },
                navigationIcon = { BackArrow(actions.onBack) },
            )
        },
        containerColor = Waddle.colors.bg,
    ) { padding ->
        Box(modifier = Modifier.fillMaxSize().padding(padding), contentAlignment = Alignment.TopCenter) {
            Announcements(state.meeting)
            when (val meeting = state.meeting) {
                Meeting.Loading -> Loading()
                Meeting.Unavailable -> EmptyState(
                    icon = Icons.Outlined.CloudOff,
                    title = stringResource(R.string.meeting_unavailable_title),
                    body = stringResource(R.string.meeting_unavailable_body),
                    tone = EmptyStateTone.PROBLEM,
                    action = { PillButton(stringResource(R.string.action_retry), actions.onRetry) },
                )
                Meeting.NotFound -> EmptyState(
                    icon = Icons.Outlined.EventBusy,
                    title = stringResource(R.string.meeting_not_found_title),
                    body = stringResource(R.string.meeting_not_found_body),
                    action = { CalendarButton(actions) },
                )
                is Meeting.NoRoom -> EmptyState(
                    icon = Icons.Outlined.MeetingRoom,
                    title = meeting.title,
                    body = stringResource(R.string.meeting_no_room),
                    action = { CalendarButton(actions) },
                )
                is Meeting.WithRoom -> MeetingCard(meeting, state, actions)
            }
        }
    }
}

@Composable
private fun Loading() {
    val description = stringResource(R.string.meeting_loading)
    Box(modifier = Modifier.fillMaxSize(), contentAlignment = Alignment.Center) {
        CircularProgressIndicator(
            color = Waddle.colors.action,
            modifier = Modifier.semantics { contentDescription = description },
        )
    }
}

@Composable
private fun CalendarButton(actions: MeetingActions) {
    PillButton(stringResource(R.string.meeting_calendar), actions.onOpenCalendar, tone = PillTone.QUIET)
}

@Composable
private fun MeetingCard(meeting: Meeting.WithRoom, state: MeetingUiState, actions: MeetingActions) {
    val live = meeting is Meeting.Open && meeting.started
    Column(
        modifier = Modifier
            .verticalScroll(rememberScrollState())
            .padding(Waddle.space.md)
            .widthIn(max = CARD_WIDTH),
    ) {
        HuddleCard(modifier = Modifier.fillMaxWidth(), live = live) {
            Column(verticalArrangement = Arrangement.spacedBy(Waddle.space.sm)) {
                Kicker(kickerOf(LocalContext.current, meeting, state.nowMs), live = live)
                Text(
                    text = meeting.title,
                    style = Waddle.type.title,
                    color = Waddle.colors.fg,
                    modifier = Modifier.semantics { heading() },
                )
                when (meeting) {
                    is Meeting.Upcoming -> {
                        Details(meeting.date)
                        if (state.call != MeetingCall.NOT_OFFERED) Note(stringResource(R.string.meeting_upcoming_body))
                    }
                    is Meeting.Open -> Details(meeting.date)
                    is Meeting.Ended -> Note(endedText(LocalContext.current, meeting.endedMs))
                }
                state.problem?.let { Problem(it) }
                // Why there is no Join, unless an attempt has just said so.
                val isUnexplained = meeting !is Meeting.Ended && state.problem != MeetingProblem.NO_CALLS
                if (isUnexplained && state.call == MeetingCall.NOT_OFFERED) {
                    Note(stringResource(R.string.meeting_problem_no_calls))
                }
                Buttons(meeting, state, actions)
            }
        }
    }
}

@Composable
private fun Details(date: MeetingDate) {
    Text(whenOf(LocalContext.current, date), style = Waddle.type.body, color = Waddle.colors.fg)
    listOfNotNull(date.location, date.description).filter { it.isNotBlank() }.forEach { Note(it) }
}

@Composable
private fun Note(text: String) {
    Text(text, style = Waddle.type.body, color = Waddle.colors.fgMuted)
}

@Composable
private fun Problem(problem: MeetingProblem) {
    Text(
        text = stringResource(textOf(problem)),
        style = Waddle.type.body,
        color = Waddle.colors.dangerText,
        modifier = Modifier.semantics { liveRegion = LiveRegionMode.Polite },
    )
}

@Composable
private fun ColumnScope.Buttons(meeting: Meeting.WithRoom, state: MeetingUiState, actions: MeetingActions) {
    val idle = state.opening == null
    val canJoin = meeting is Meeting.Open && state.call in listOf(MeetingCall.NONE, MeetingCall.ELSEWHERE)
    if (canJoin) {
        val joinable = idle && state.call == MeetingCall.NONE
        PillButton(
            text = stringResource(
                when {
                    state.opening == OpenMode.JOIN_CALL -> R.string.meeting_joining
                    state.call == MeetingCall.ELSEWHERE -> R.string.call_join_busy
                    else -> R.string.meeting_join
                },
            ),
            onClick = actions.onJoin,
            modifier = Modifier.align(Alignment.Start),
            // The live glow would shine through a disabled pill and drown its label.
            tone = if (joinable) PillTone.LIVE else PillTone.PRIMARY,
            enabled = joinable,
        )
    }
    PillButton(
        text = stringResource(
            when {
                state.opening == OpenMode.ROOM_ONLY -> R.string.meeting_opening
                canJoin -> R.string.meeting_open_without_joining
                else -> R.string.meeting_open_room
            },
        ),
        onClick = actions.onOpenRoom,
        modifier = Modifier.align(Alignment.Start),
        tone = PillTone.QUIET,
        enabled = idle,
    )
    if (state.problem == MeetingProblem.LEFT_ROOM) {
        PillButton(
            text = stringResource(R.string.rooms_browse_title),
            onClick = actions.onBrowseRooms,
            modifier = Modifier.align(Alignment.Start),
            tone = PillTone.QUIET,
        )
    }
    if (meeting is Meeting.Ended) CalendarButton(actions)
}

/** Says when the meeting opens, starts or ends on its own, and not each minute that passes. */
@Composable
private fun Announcements(meeting: Meeting) {
    var previous by remember { mutableStateOf(meeting) }
    var announcement by remember { mutableStateOf<Int?>(null) }
    LaunchedEffect(meeting) {
        announcementOf(previous, meeting)?.let { announcement = it }
        previous = meeting
    }
    val text = announcement?.let { stringResource(it) }.orEmpty()
    Box(
        modifier = Modifier.size(1.dp).semantics {
            liveRegion = LiveRegionMode.Polite
            contentDescription = text
        },
    )
}

private val CARD_WIDTH = 560.dp
