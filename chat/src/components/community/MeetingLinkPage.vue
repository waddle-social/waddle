<script setup lang="ts">
import { computed, nextTick, onMounted, onUnmounted, ref, watch } from "vue";
import { Clock3, MapPin } from "lucide-vue-next";
import MobilePageHeader from "@/components/ui/MobilePageHeader.vue";
import PageStatus from "@/components/ui/PageStatus.vue";
import { pageClasses as page } from "@/components/community/pages/page-classes";
import { meetingRoomOpenProblem, type MeetingRoomOpenResult } from "@/lib/meeting-join";
import { formatMeetingInstant, formatMeetingStartsIn, formatMeetingTime } from "@/lib/meeting-time";
import type { CalendarMaster } from "@/lib/xmpp/event-expansion";
import { meetingLinkNextChangeMs, resolveMeetingLink, type MeetingLinkState } from "@/lib/xmpp/meeting-link";
import { ARCHIVED_ROOM_REASON } from "@/lib/xmpp/meeting-room";
import { css, cx } from "styled-system/css";
import { btn } from "styled-system/recipes";

/**
 * Where a meeting link (`/meet/<event id>`) lands: what the meeting is,
 * whether it can be joined now, and the way into its room and call. The
 * answer comes from the loaded calendar and the clock, so the page turns
 * from "starts in…" to "join" on its own when the time comes.
 */
const props = withDefaults(defineProps<{
  eventId: string;
  /** The loaded calendar: masters with their overrides. */
  calendar: readonly CalendarMaster[];
  /** The calendar has been fetched, so a missing event is really missing. */
  hasLoaded: boolean;
  /** Why the calendar could not be fetched, if it could not. */
  error: string | null;
  /** Open the meeting's room, and its call with `joinCall`. */
  openRoom: (roomJid: string, options: { joinCall: boolean }) => Promise<MeetingRoomOpenResult>;
  /** Whether the room is archived: closed to new activity, still readable. */
  isRoomArchived?: (roomJid: string) => boolean;
  /** The clock, for previews and tests; the real one when left out. */
  now?: () => number;
  /** How long a calendar that never answers is waited for. */
  loadTimeoutMs?: number;
}>(), { isRoomArchived: () => false, now: () => Date.now(), loadTimeoutMs: 20_000 });

const emit = defineEmits<{
  refresh: [];
  openEvents: [];
  openNav: [];
}>();

// ─── Clock ────────────────────────────────────────────────────────────────────

/** Relative times ("in 12 minutes") are refreshed at least this often. */
const TICK_MS = 30_000;
const nowMs = ref(props.now());
const state = computed<MeetingLinkState>(() => resolveMeetingLink(props.calendar, props.eventId, nowMs.value));

let tickTimer: ReturnType<typeof setTimeout> | null = null;
function scheduleTick() {
  if (tickTimer) clearTimeout(tickTimer);
  tickTimer = null;
  const changesAtMs = meetingLinkNextChangeMs(state.value);
  // Only a calendar change can move an ended or missing meeting.
  if (changesAtMs === null) return;
  const delay = Math.min(TICK_MS, Math.max(0, changesAtMs - props.now()) + 50);
  tickTimer = setTimeout(() => { nowMs.value = props.now(); }, delay);
}
// A background tab's timers are throttled: catch up when it is looked at again.
function onVisible() {
  if (document.visibilityState === "visible") nowMs.value = props.now();
}

// ─── Loading ──────────────────────────────────────────────────────────────────

const loadTimedOut = ref(false);
let loadTimer: ReturnType<typeof setTimeout> | null = null;
function startLoadTimer() {
  if (loadTimer) clearTimeout(loadTimer);
  loadTimedOut.value = false;
  loadTimer = setTimeout(() => { loadTimedOut.value = true; }, props.loadTimeoutMs);
}
// The calendar is dropped while the connection is down: wait for it again,
// and again not for ever.
watch(() => props.hasLoaded, (loaded) => {
  if (!loaded) startLoadTimer();
});
const status = computed<"ready" | "error" | "loading">(() => {
  if (props.hasLoaded) return "ready";
  return props.error || loadTimedOut.value ? "error" : "loading";
});
function retry() {
  startLoadTimer();
  emit("refresh");
}

// ─── What the page says ───────────────────────────────────────────────────────

interface MeetingView {
  title: string;
  kicker?: string;
  time?: string;
  body?: string;
}

const view = computed<MeetingView>(() => {
  const current = state.value;
  if (archived.value && current.kind !== "not-found") {
    return { title: current.event.summary, kicker: "Archived", body: `This meeting is over. ${ARCHIVED_ROOM_REASON}` };
  }
  switch (current.kind) {
    case "not-found":
      return {
        title: "Meeting not found",
        body: "This meeting was cancelled, or the link is wrong. We can't tell which from here. Check with whoever sent it.",
      };
    case "no-room":
      return {
        title: current.event.summary,
        body: "This event has no room to meet in. The organiser can add one.",
      };
    case "upcoming":
      return {
        title: current.occurrence.summary || current.event.summary,
        kicker: `Starts ${formatMeetingStartsIn(current.occurrence.startMs, nowMs.value)}`,
        time: formatMeetingTime(current.occurrence),
        body: "You can join from 15 minutes before it starts. This page updates on its own.",
      };
    case "open":
      return {
        title: current.occurrence.summary || current.event.summary,
        kicker: current.started
          ? "Happening now"
          : `Starts ${formatMeetingStartsIn(current.occurrence.startMs, nowMs.value)}`,
        time: formatMeetingTime(current.occurrence),
      };
    case "ended":
      return {
        title: current.occurrence?.summary || current.event.summary,
        kicker: "Ended",
        body: current.occurrence
          ? `This meeting ended ${formatMeetingInstant(current.occurrence.endMs)}.`
          : "This meeting has no dates left.",
      };
  }
});
/** The meeting's room is archived: there is nothing to join, only to read. */
const archived = computed(() => {
  const current = state.value;
  return "roomJid" in current && props.isRoomArchived(current.roomJid);
});
const event = computed(() => (state.value.kind === "not-found" ? null : state.value.event));
const roomJid = computed(() => ("roomJid" in state.value ? state.value.roomJid : null));
const isOpen = computed(() => !archived.value && state.value.kind === "open");
const isLive = computed(() => isOpen.value && state.value.kind === "open" && state.value.started);

// ─── Announcements ────────────────────────────────────────────────────────────

/** Read out when the clock moves the meeting on, not on arrival. */
const announcement = ref("");
const phase = computed(() => {
  const current = state.value;
  return current.kind === "open" ? (current.started ? "started" : "open") : current.kind;
});
watch([phase, () => props.eventId, status] as const, ([next, eventId, nextStatus], [previous, previousEventId, previousStatus]) => {
  // Only the same meeting moving on while it is on screen is news.
  if (eventId !== previousEventId || nextStatus !== "ready" || previousStatus !== "ready" || next === previous) return;
  const wasAhead = previous === "upcoming" || previous === "open";
  if (next === "open" && previous === "upcoming") announcement.value = "The meeting is open. You can join now.";
  else if (next === "started" && wasAhead) announcement.value = "The meeting has started.";
  else if (next === "ended" && (wasAhead || previous === "started")) announcement.value = "The meeting has ended.";
  else if (next === "not-found") announcement.value = "The meeting was cancelled.";
});

// ─── Opening the room ─────────────────────────────────────────────────────────

const opening = ref<"call" | "room" | null>(null);
const problem = ref<string | null>(null);
/** Counts the requests to open a room, so that only the latest one is answered. */
let openRequest = 0;
async function open(joinCall: boolean) {
  const room = roomJid.value;
  if (!room || opening.value) return;
  const request = ++openRequest;
  opening.value = joinCall ? "call" : "room";
  problem.value = null;
  let result: string | null;
  try {
    result = meetingRoomOpenProblem(await props.openRoom(room, { joinCall }));
  } catch {
    result = meetingRoomOpenProblem("failed");
  }
  // The page has moved on to another meeting: this answer is not its.
  if (request !== openRequest) return;
  problem.value = result;
  opening.value = null;
}

// ─── Arrival ──────────────────────────────────────────────────────────────────

const heading = ref<HTMLElement | null>(null);
function focusHeading() {
  void nextTick(() => heading.value?.focus());
}
watch(() => props.eventId, () => {
  // Another meeting: what was being opened, and what went wrong, was the last one's.
  openRequest += 1;
  opening.value = null;
  problem.value = null;
  announcement.value = "";
  nowMs.value = props.now();
  focusHeading();
});
watch(status, (next) => {
  if (next !== "ready") return;
  nowMs.value = props.now();
  // The heading is a new element once the meeting is loaded.
  focusHeading();
});

onMounted(() => {
  focusHeading();
  if (!props.hasLoaded) startLoadTimer();
  watch(state, scheduleTick, { immediate: true });
  document.addEventListener("visibilitychange", onVisible);
});
onUnmounted(() => {
  if (tickTimer) clearTimeout(tickTimer);
  if (loadTimer) clearTimeout(loadTimer);
  document.removeEventListener("visibilitychange", onVisible);
});

// ─── Classes ──────────────────────────────────────────────────────────────────

const primaryButtonClass = btn({ variant: "primary" });
const quietButtonClass = btn();
const srOnlyClass = css({ srOnly: true });
const ui = {
  panel: css({
    display: "flex",
    flexDirection: "column",
    gap: "3",
    maxWidth: "680px",
    padding: "5",
    borderRadius: "panel",
    bg: "surface",
    border: "1px solid {colors.border.soft}",
    "&[data-live]": { borderColor: "live" },
  }),
  kicker: cx(page.kicker, css({ color: "action.text" })),
  title: cx(page.h1, css({ overflowWrap: "anywhere", _focusVisible: { outline: "none" } })),
  meta: css({
    display: "flex",
    alignItems: "center",
    gap: "1.5",
    margin: 0,
    textStyle: "caption",
    color: "fg.muted",
    "& svg": { width: "14px", height: "14px", flex: "none" },
  }),
  time: css({ display: "flex", alignItems: "center", gap: "1.5", margin: 0, textStyle: "body", "& svg": { width: "16px", height: "16px", flex: "none", color: "fg.muted" } }),
  body: css({ margin: 0, textStyle: "body", color: "fg.muted" }),
  desc: css({ margin: 0, fontSize: "sm", lineHeight: "sm", whiteSpace: "pre-wrap", overflowWrap: "anywhere" }),
  actions: css({
    display: "flex",
    alignItems: "center",
    gap: "2",
    flexWrap: "wrap",
    mt: "2",
    "& > button": { _narrow: { width: "100%", height: "48px", justifyContent: "center" } },
  }),
  problem: css({
    margin: 0,
    padding: "{spacing.3} {spacing.4}",
    borderRadius: "panel",
    bg: "danger.subtle",
    border: "1px solid {colors.danger}",
    fontSize: "sm",
  }),
};
</script>

<template>
  <section :class="page.root" aria-labelledby="meeting-link-title">
    <MobilePageHeader title="Meeting" @back="emit('openNav')" />
    <div :class="page.scroll">
      <div :class="page.content">
        <template v-if="status !== 'ready'">
          <h1 id="meeting-link-title" ref="heading" :class="ui.title" tabindex="-1">Meeting</h1>
          <PageStatus v-if="status === 'loading'" state="loading" label="Loading the meeting…" />
          <PageStatus
            v-else
            state="error"
            message="Couldn't load this meeting. Check your connection and try again."
            @retry="retry"
          />
        </template>

        <div v-else :class="ui.panel" :data-live="isLive ? '' : undefined" :data-meeting="archived ? 'archived' : state.kind">
          <p v-if="view.kicker" :class="isLive ? page.liveKicker : ui.kicker">
            <span v-if="isLive" :class="page.ember" aria-hidden="true" />
            {{ view.kicker }}
          </p>
          <h1 id="meeting-link-title" ref="heading" :class="ui.title" tabindex="-1">{{ view.title }}</h1>
          <p v-if="view.time" :class="ui.time">
            <Clock3 aria-hidden="true" />
            {{ view.time }}
          </p>
          <p v-if="!archived && (state.kind === 'upcoming' || state.kind === 'open') && state.occurrence.location" :class="ui.meta">
            <MapPin aria-hidden="true" />
            {{ state.occurrence.location }}
          </p>
          <p
            v-if="!archived && (state.kind === 'upcoming' || state.kind === 'open') && state.occurrence.description"
            :class="ui.desc"
          >{{ state.occurrence.description }}</p>
          <p v-if="view.body" :class="ui.body">{{ view.body }}</p>

          <div :class="ui.actions">
            <template v-if="isOpen">
              <button type="button" :class="primaryButtonClass" :disabled="opening !== null" @click="open(true)">
                {{ opening === "call" ? "Joining…" : "Join meeting" }}
              </button>
              <button type="button" :class="quietButtonClass" :disabled="opening !== null" @click="open(false)">
                {{ opening === "room" ? "Opening…" : "Open room without joining" }}
              </button>
            </template>
            <button
              v-else-if="archived"
              type="button"
              :class="primaryButtonClass"
              :disabled="opening !== null"
              @click="open(false)"
            >
              {{ opening === "room" ? "Opening…" : "Open room" }}
            </button>
            <template v-else>
              <button
                v-if="state.kind !== 'upcoming'"
                type="button"
                :class="primaryButtonClass"
                @click="emit('openEvents')"
              >
                Go to the calendar
              </button>
              <button
                v-if="roomJid"
                type="button"
                :class="state.kind === 'upcoming' ? primaryButtonClass : quietButtonClass"
                :disabled="opening !== null"
                @click="open(false)"
              >
                {{ opening === "room" ? "Opening…" : "Open room" }}
              </button>
            </template>
          </div>
          <p v-if="problem" :class="ui.problem" role="alert">{{ problem }}</p>
        </div>

        <p :class="srOnlyClass" role="status" aria-live="polite" aria-atomic="true">{{ announcement }}</p>
      </div>
    </div>
  </section>
</template>
