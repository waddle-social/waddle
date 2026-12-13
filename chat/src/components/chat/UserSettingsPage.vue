<script setup lang="ts">
import AppSelect from "@/components/ui/AppSelect.vue";
import { nextTick, onBeforeUnmount, onMounted, reactive, ref, watch } from "vue";
import { ChevronLeft } from "lucide-vue-next";
import spotError from "@waddle/design/assets/spot-error.svg?url";
import { css, cx } from "styled-system/css";
import { btn, seg, toggle } from "styled-system/recipes";
import { feedbackClass, settingsClasses as sc, type FeedbackTone } from "@/components/chat/settings-classes";
import { useTheme, type ThemeMode } from "@/preferences/theme";
import UserAvatar from "@/components/ui/UserAvatar.vue";
import ChatStateSwitcher from "@/components/chat/ChatStateSwitcher.vue";
import ConsistentColorSwitcher from "@/components/chat/ConsistentColorSwitcher.vue";
import ReadReceiptSwitcher from "@/components/chat/ReadReceiptSwitcher.vue";
import ScrollDirectionSwitcher from "@/components/chat/ScrollDirectionSwitcher.vue";
import VCardEditor from "@/components/chat/VCardEditor.vue";
import { useServiceWorkerUpdate } from "@/shell/service-worker-update";
import VersionFooter from "@/components/chat/VersionFooter.vue";
import ConfirmDialog from "@/components/ui/ConfirmDialog.vue";
import CallSettingsDialog from "@/components/calls/CallSettingsDialog.vue";
import type { XmppServerVersion } from "@/shell/version";
import type { WaddleSession } from "@/lib/server-auth";
import type { BrowserXmppClient } from "@/lib/xmpp-client";
import { clearManualActivity, setManualActivity } from "@/presence/self-activity";
import {
  buildActivityPublication,
  buildMoodPublication,
  describeActivityPublication,
  describeMoodPublication,
  formatPepKeyword,
  GENERAL_ACTIVITIES,
  MOOD_KINDS,
  normalizeActivitySpecific,
  type ActivityStatusDraft,
  type ActivityValidationErrors,
  type MoodStatusDraft,
} from "@/lib/status-publication-ui";

const { canApplyUpdate, applyUpdate } = useServiceWorkerUpdate();

const props = defineProps<{
  session: WaddleSession;
  xmppClient?: BrowserXmppClient | null;
  messageSoundsEnabled?: boolean;
  notificationPermission?: NotificationPermission;
  notificationsEnabled?: boolean;
  webCommitSha?: string;
  serverVersion?: XmppServerVersion | null;
  /** The section to open at, by its id ("status", "profile", …). */
  section?: string | null;
}>();

/** The page's sections, in order; each `id` is the section's element id. */
const SECTIONS = [
  { id: "profile", label: "Profile" },
  { id: "status", label: "Status" },
  { id: "appearance", label: "Appearance" },
  { id: "notifications", label: "Notifications" },
  { id: "messages", label: "Messages" },
  { id: "voice-video", label: "Voice & video" },
  { id: "about", label: "About" },
] as const;
function goToSection(id: string) {
  document.getElementById(id)?.scrollIntoView({ block: "start" });
}
watch(() => props.section, (id) => { if (id) void nextTick(() => goToSection(id)); }, { immediate: true });
const sectionNavClass = css({ display: "flex", flexWrap: "wrap", gap: "1.5" });
const sectionLinkClass = btn({ size: "sm" });

const emit = defineEmits<{
  close: [];
  logout: [];
  "toggle-message-sounds": [];
  "request-notifications": [];
  "toggle-notifications": [];
}>();

interface StatusFeedback {
  tone: FeedbackTone;
  message: string;
}

const pageScrollClass = css({ flex: 1, minWidth: 0, minHeight: 0, overflowY: "auto", bg: "bg", color: "fg" });
const pageClass = css({
  width: "100%",
  maxWidth: "form",
  boxSizing: "border-box",
  display: "flex",
  flexDirection: "column",
  gap: "4",
  padding: "{spacing.4} {spacing.3} {spacing.12}",
  md: { gap: "6", padding: "{spacing.8} {spacing.10} {spacing.16}" },
});
const headClass = css({ display: "flex", flexDirection: "column", alignItems: "flex-start", gap: "3" });
const backClass = cx(btn({ size: "sm" }), css({ _coarse: { minHeight: "target" } }));
const titleClass = css({
  position: "absolute", width: "1px", height: "1px", overflow: "hidden", clip: "rect(0 0 0 0)", whiteSpace: "nowrap",
  md: { position: "static", width: "auto", height: "auto", overflow: "visible", clip: "auto", margin: 0, font: "700 {fontSizes.3xl}/{lineHeights.3xl} {fonts.display}", letterSpacing: "-0.01em" },
});
const offlineClass = css({
  display: "flex",
  alignItems: "center",
  gap: "2.5",
  margin: 0,
  padding: "{spacing.3} {spacing.4}",
  borderRadius: "control",
  bg: "color-mix(in srgb, {colors.presence.away} 12%, transparent)",
  border: "1px solid color-mix(in srgb, {colors.presence.away} 40%, transparent)",
  fontSize: "sm",
  "& img": { width: "36px", height: "36px", flex: "none" },
});
const themeGridClass = css({ display: "grid", gridTemplateColumns: "repeat(3, minmax(0, 1fr))", gap: "3" });
const themeOptionClass = css({
  display: "flex",
  flexDirection: "column",
  gap: "2",
  padding: "2.5",
  borderRadius: "control",
  border: "2px solid {colors.border.soft}",
  cursor: "pointer",
  "&:has(input:checked)": { borderColor: "action" },
  "&:has(input:focus-visible)": { outline: "focus", outlineOffset: "2px" },
});
const themeSwatchClass = css({
  display: "flex",
  alignItems: "flex-end",
  gap: "1",
  height: "56px",
  boxSizing: "border-box",
  padding: "2",
  borderRadius: "sm",
  bg: "bg",
  border: "1px solid {colors.border}",
  "& > :first-child": { width: "40%", height: "10px", borderRadius: "pill", bg: "surface.2", border: "1px solid {colors.border.soft}" },
  "& > :last-child": { width: "30%", height: "10px", borderRadius: "pill", bg: "action", marginLeft: "auto" },
});
const themeLabelClass = css({ display: "flex", alignItems: "center", gap: "2", fontSize: "sm", "& input": { accentColor: "action", margin: 0 } });
const segClass = seg();
const statusSegClass = [segClass, css({ alignSelf: "flex-start" })];
const rowClass = css({ display: "flex", alignItems: "center", gap: "3", flexWrap: "wrap" });
const rowCopyClass = css({ flex: 1, minWidth: 0, display: "flex", flexDirection: "column", gap: "0.5", fontSize: "md" });
const switchClass = toggle();
const formClass = css({ display: "flex", flexDirection: "column", gap: "4" });
const dangerClass = btn({ variant: "danger" });

// Escape closes Settings, unless a field, menu or dialog has the key.
function onKeydown(event: KeyboardEvent) {
  if (event.key !== "Escape" || event.defaultPrevented) return;
  const target = event.target instanceof Element ? event.target : null;
  if (target?.closest("input, textarea, select, [contenteditable='true'], [role='dialog'], [role='alertdialog'], [role='menu'], [role='listbox'], [role='combobox']")) return;
  emit("close");
}
onMounted(() => window.addEventListener("keydown", onKeydown));
onBeforeUnmount(() => window.removeEventListener("keydown", onKeydown));

const callSettingsOpen = ref(false);
const signOutOpen = ref(false);

function confirmSignOut() {
  signOutOpen.value = false;
  emit("logout");
}

function toggleDesktopNotifications() {
  if (props.notificationPermission === "denied") return;
  emit(props.notificationPermission === "granted" ? "toggle-notifications" : "request-notifications");
}

const { mode: themeMode, setTheme } = useTheme();
const themeOptions: ReadonlyArray<{ value: ThemeMode; label: string }> = [
  { value: "system", label: "System" },
  { value: "night", label: "Night" },
  { value: "daylight", label: "Daylight" },
];

type StatusTab = "mood" | "activity" | "tune";
const statusTabs: ReadonlyArray<{ value: StatusTab; label: string }> = [
  { value: "mood", label: "Mood" },
  { value: "activity", label: "Activity" },
  { value: "tune", label: "Listening" },
];
const statusTab = ref<StatusTab>("mood");

const moodOptions = MOOD_KINDS.map((kind) => ({
  value: kind,
  label: formatPepKeyword(kind),
}));

const activityOptions = GENERAL_ACTIVITIES.map((general) => ({
  value: general,
  label: formatPepKeyword(general),
}));

const moodDraft = reactive<MoodStatusDraft>({
  kind: "",
  text: "",
});

const activityDraft = reactive<ActivityStatusDraft>({
  general: "",
  specific: "",
  text: "",
});

/** XEP-0118 user tune: what is playing, by artist and title. */
const tuneDraft = reactive({ artist: "", title: "" });

const moodBusy = ref(false);
const activityBusy = ref(false);
const tuneBusy = ref(false);

const moodFeedback = ref<StatusFeedback>({
  tone: "muted",
  message: "Share a quick sense of how the day feels right now.",
});
const activityFeedback = ref<StatusFeedback>({
  tone: "muted",
  message: "Publish a broad activity and add a more specific detail if it helps.",
});
const tuneFeedback = ref<StatusFeedback>({
  tone: "muted",
  message: "Share what you are listening to right now.",
});
const activityErrors = ref<ActivityValidationErrors>({});

// Start from what is already published, so the form shows the current mood,
// activity and tune instead of looking empty.
watch(
  () => props.xmppClient,
  async (client) => {
    if (!client) return;
    const profile = await client.fetchUserPepProfile(props.session.jid).catch(() => null);
    if (profile?.mood && !moodDraft.kind) {
      moodDraft.kind = profile.mood.kind;
      moodDraft.text = profile.mood.text ?? "";
    }
    if (profile?.activity && !activityDraft.general) {
      activityDraft.general = profile.activity.general;
      activityDraft.specific = profile.activity.specific ?? "";
      activityDraft.text = profile.activity.text ?? "";
    }
    if (profile?.tune && !tuneDraft.artist && !tuneDraft.title) {
      tuneDraft.artist = profile.tune.artist ?? "";
      tuneDraft.title = profile.tune.title ?? "";
    }
  },
  { immediate: true },
);

function normalizeError(value: unknown): string {
  return value instanceof Error ? value.message : "Something went wrong.";
}

function resetMoodDraft() {
  moodDraft.kind = "";
  moodDraft.text = "";
}

function resetActivityDraft() {
  activityDraft.general = "";
  activityDraft.specific = "";
  activityDraft.text = "";
}

function applyActivityDraft() {
  activityDraft.specific = normalizeActivitySpecific(activityDraft.specific);
  activityDraft.text = activityDraft.text.trim();
}

async function publishMoodStatus() {
  const { publication, error } = buildMoodPublication(moodDraft);
  if (!publication) {
    moodFeedback.value = {
      tone: "error",
      message: error ?? "Choose a mood to share.",
    };
    return;
  }
  if (!props.xmppClient) {
    moodFeedback.value = { tone: "error", message: "Reconnect before publishing your mood." };
    return;
  }

  moodBusy.value = true;
  try {
    await props.xmppClient.publishMood(publication);
    moodDraft.text = publication.text ?? "";
    moodFeedback.value = {
      tone: "success",
      message: describeMoodPublication(publication),
    };
  } catch (error) {
    moodFeedback.value = {
      tone: "error",
      message: normalizeError(error),
    };
  } finally {
    moodBusy.value = false;
  }
}

async function clearMoodStatus() {
  if (!props.xmppClient) {
    moodFeedback.value = { tone: "error", message: "Reconnect before clearing your mood." };
    return;
  }

  moodBusy.value = true;
  try {
    await props.xmppClient.retractMood();
    resetMoodDraft();
    moodFeedback.value = {
      tone: "success",
      message: "Mood cleared.",
    };
  } catch (error) {
    moodFeedback.value = {
      tone: "error",
      message: normalizeError(error),
    };
  } finally {
    moodBusy.value = false;
  }
}

async function publishTuneStatus() {
  const artist = tuneDraft.artist.trim();
  const title = tuneDraft.title.trim();
  if (!artist && !title) {
    tuneFeedback.value = { tone: "error", message: "Add an artist or a title to share." };
    return;
  }
  if (!props.xmppClient) {
    tuneFeedback.value = { tone: "error", message: "Reconnect before publishing what you are listening to." };
    return;
  }

  tuneBusy.value = true;
  try {
    await props.xmppClient.publishTune({ ...(artist ? { artist } : {}), ...(title ? { title } : {}) });
    tuneDraft.artist = artist;
    tuneDraft.title = title;
    tuneFeedback.value = {
      tone: "success",
      message: `Listening to ${[title, artist].filter(Boolean).join(" — ")}.`,
    };
  } catch (error) {
    tuneFeedback.value = { tone: "error", message: normalizeError(error) };
  } finally {
    tuneBusy.value = false;
  }
}

async function clearTuneStatus() {
  if (!props.xmppClient) {
    tuneFeedback.value = { tone: "error", message: "Reconnect before clearing what you are listening to." };
    return;
  }

  tuneBusy.value = true;
  try {
    await props.xmppClient.retractTune();
    tuneDraft.artist = "";
    tuneDraft.title = "";
    tuneFeedback.value = { tone: "success", message: "Listening cleared." };
  } catch (error) {
    tuneFeedback.value = { tone: "error", message: normalizeError(error) };
  } finally {
    tuneBusy.value = false;
  }
}

async function publishActivityStatus() {
  const { publication, errors } = buildActivityPublication(activityDraft);
  activityErrors.value = errors;
  if (!publication) {
    activityFeedback.value = {
      tone: "error",
      message: "Check the activity fields and try again.",
    };
    return;
  }
  if (!props.xmppClient) {
    activityFeedback.value = { tone: "error", message: "Reconnect before publishing your activity." };
    return;
  }

  activityBusy.value = true;
  try {
    setManualActivity(publication);
    applyActivityDraft();
    activityFeedback.value = {
      tone: "success",
      message: describeActivityPublication(publication),
    };
  } catch (error) {
    activityFeedback.value = {
      tone: "error",
      message: normalizeError(error),
    };
  } finally {
    activityBusy.value = false;
  }
}

async function clearActivityStatus() {
  activityErrors.value = {};
  if (!props.xmppClient) {
    activityFeedback.value = { tone: "error", message: "Reconnect before clearing your activity." };
    return;
  }

  activityBusy.value = true;
  try {
    clearManualActivity();
    resetActivityDraft();
    activityFeedback.value = {
      tone: "success",
      message: "Activity cleared.",
    };
  } catch (error) {
    activityFeedback.value = {
      tone: "error",
      message: normalizeError(error),
    };
  } finally {
    activityBusy.value = false;
  }
}

</script>


<template>
  <div :class="pageScrollClass">
    <main :class="pageClass">
      <header :class="headClass">
        <button type="button" :class="backClass" @click="emit('close')">
          <ChevronLeft aria-hidden="true" />
          Back
        </button>
        <h1 :class="titleClass">Settings</h1>
      </header>

      <p v-if="!xmppClient" :class="offlineClass" role="status">
        <img :src="spotError" alt="" />
        Reconnect to edit your profile, mood and activity.
      </p>

      <nav :class="sectionNavClass" aria-label="Settings sections">
        <button v-for="item in SECTIONS" :key="item.id" type="button" :class="sectionLinkClass" @click="goToSection(item.id)">
          {{ item.label }}
        </button>
      </nav>

      <div id="profile">
        <VCardEditor :xmpp-client="xmppClient" :self-jid="session.jid">
          <template #avatar>
            <UserAvatar :name="session.username" :jid="session.jid" :fallback-src="session.avatar_url" size="lg" />
          </template>
        </VCardEditor>
      </div>

      <section id="status" :class="sc.card" aria-labelledby="status-title">
        <div :class="sc.cardHead">
          <h2 id="status-title" :class="sc.heading">Mood &amp; activity</h2>
          <p :class="sc.caption">Shown to your contacts next to your name.</p>
        </div>
        <div role="group" aria-label="Mood, activity or listening" :class="statusSegClass">
          <button
            v-for="tab in statusTabs"
            :key="tab.value"
            type="button"
            :aria-pressed="statusTab === tab.value"
            @click="statusTab = tab.value"
          >
            {{ tab.label }}
          </button>
        </div>

        <form v-if="statusTab === 'mood'" :class="formClass" aria-label="Mood" @submit.prevent="publishMoodStatus">
          <div :class="sc.grid">
            <label :class="sc.label">
              Mood
              <AppSelect v-model="moodDraft.kind" :options="moodOptions" placeholder="Choose a mood" :class="sc.input" />
            </label>
            <label :class="sc.label">
              Note (optional)
              <input
                v-model="moodDraft.text"
                :class="sc.input"
                maxlength="160"
                placeholder="Settled in and ready to catch up."
                type="text"
              />
            </label>
          </div>
          <div :class="sc.actions">
            <button type="submit" :class="sc.primary" :disabled="moodBusy || !xmppClient">
              {{ moodBusy ? "Sharing…" : "Set mood" }}
            </button>
            <button type="button" :class="sc.secondary" :disabled="moodBusy || !xmppClient" @click="clearMoodStatus">
              Clear
            </button>
            <p :class="feedbackClass(moodFeedback.tone)" aria-live="polite">{{ moodFeedback.message }}</p>
          </div>
        </form>

        <form v-else-if="statusTab === 'activity'" :class="formClass" aria-label="Activity" @submit.prevent="publishActivityStatus">
          <div :class="sc.grid">
            <label :class="sc.label">
              Activity
              <AppSelect
                v-model="activityDraft.general"
                :options="activityOptions"
                placeholder="Choose an activity"
                :class="sc.input"
                :aria-invalid="activityErrors.general ? 'true' : undefined"
              />
              <small v-if="activityErrors.general" :class="sc.hintError">{{ activityErrors.general }}</small>
            </label>
            <label :class="sc.label">
              Specific activity (optional)
              <input
                v-model="activityDraft.specific"
                :class="sc.input"
                :aria-invalid="activityErrors.specific ? 'true' : undefined"
                maxlength="64"
                placeholder="deep focus"
                type="text"
              />
              <small v-if="activityErrors.specific" :class="sc.hintError">{{ activityErrors.specific }}</small>
            </label>
            <label :class="[sc.label, sc.wide]">
              Note (optional)
              <input
                v-model="activityDraft.text"
                :class="sc.input"
                maxlength="160"
                placeholder="Heads down for the next hour."
                type="text"
              />
            </label>
          </div>
          <div :class="sc.actions">
            <button type="submit" :class="sc.primary" :disabled="activityBusy || !xmppClient">
              {{ activityBusy ? "Sharing…" : "Set activity" }}
            </button>
            <button type="button" :class="sc.secondary" :disabled="activityBusy || !xmppClient" @click="clearActivityStatus">
              Clear
            </button>
            <p :class="feedbackClass(activityFeedback.tone)" aria-live="polite">{{ activityFeedback.message }}</p>
          </div>
        </form>

        <form v-else :class="formClass" aria-label="Listening" @submit.prevent="publishTuneStatus">
          <div :class="sc.grid">
            <label :class="sc.label">
              Artist
              <input v-model="tuneDraft.artist" :class="sc.input" maxlength="160" placeholder="Nina Simone" type="text" />
            </label>
            <label :class="sc.label">
              Title
              <input v-model="tuneDraft.title" :class="sc.input" maxlength="160" placeholder="Feeling Good" type="text" />
            </label>
          </div>
          <div :class="sc.actions">
            <button type="submit" :class="sc.primary" :disabled="tuneBusy || !xmppClient">
              {{ tuneBusy ? "Sharing…" : "Set listening" }}
            </button>
            <button type="button" :class="sc.secondary" :disabled="tuneBusy || !xmppClient" @click="clearTuneStatus">
              Clear
            </button>
            <p :class="feedbackClass(tuneFeedback.tone)" aria-live="polite">{{ tuneFeedback.message }}</p>
          </div>
        </form>

      </section>

      <section id="appearance" :class="sc.card" aria-labelledby="appearance-title">
        <h2 id="appearance-title" :class="sc.heading">Appearance</h2>
        <div role="radiogroup" aria-label="Theme" :class="themeGridClass">
          <label v-for="option in themeOptions" :key="option.value" :class="themeOptionClass">
            <!-- The System swatch takes the resolved page theme. -->
            <span
              :class="themeSwatchClass"
              :data-theme="option.value === 'system' ? undefined : option.value"
              aria-hidden="true"
              ><span /><span
            /></span>
            <span :class="themeLabelClass">
              <input
                type="radio"
                name="theme"
                :value="option.value"
                :checked="themeMode === option.value"
                @change="setTheme(option.value)"
              />
              {{ option.label }}
            </span>
          </label>
        </div>
        <ConsistentColorSwitcher />
      </section>


      <section id="notifications" :class="sc.card" aria-labelledby="notifications-title">
        <h2 id="notifications-title" :class="sc.heading">Notifications</h2>
        <div :class="rowClass">
          <span :class="rowCopyClass">
            <span id="desktop-notifications-title">Desktop notifications</span>
            <span id="desktop-notifications-description" :class="sc.caption">
              {{
                notificationPermission === "denied"
                  ? "Blocked by the browser. Allow notifications for this site in your browser settings."
                  : notificationPermission === "granted" && notificationsEnabled
                    ? "Desktop notifications are on for this device."
                    : "Desktop notifications are off for this device."
              }}
            </span>
          </span>
          <button
            type="button"
            role="switch"
            :class="switchClass"
            :aria-checked="notificationPermission === 'granted' && notificationsEnabled === true"
            :disabled="notificationPermission === 'denied'"
            aria-labelledby="desktop-notifications-title"
            aria-describedby="desktop-notifications-description"
            @click="toggleDesktopNotifications"
          />
        </div>
        <div :class="rowClass">
          <span :class="rowCopyClass">
            <span id="message-sounds-title">Message sounds</span>
            <span id="message-sounds-description" :class="sc.caption">
              {{ messageSoundsEnabled !== false ? "In-app sounds are on for this device." : "In-app sounds are off for this device." }}
            </span>
          </span>
          <button
            type="button"
            role="switch"
            :class="switchClass"
            :aria-checked="messageSoundsEnabled !== false"
            aria-labelledby="message-sounds-title"
            aria-describedby="message-sounds-description"
            @click="emit('toggle-message-sounds')"
          />
        </div>
      </section>

      <section id="messages" :class="sc.card" aria-labelledby="messages-title">
        <h2 id="messages-title" :class="sc.heading">Messages</h2>
        <ScrollDirectionSwitcher />
        <ReadReceiptSwitcher />
        <ChatStateSwitcher />
      </section>

      <section id="voice-video" :class="sc.card" aria-labelledby="voice-video-title">
        <div :class="rowClass">
          <span :class="rowCopyClass">
            <h2 id="voice-video-title" :class="sc.heading">Voice &amp; video</h2>
            <span :class="sc.caption">Microphone, camera, speaker and background for huddles and calls.</span>
          </span>
          <button type="button" :class="sc.secondary" aria-label="Open voice and video settings" @click="callSettingsOpen = true">
            Open
          </button>
        </div>
      </section>

      <section id="about" :class="sc.card" aria-labelledby="about-title">
        <h2 id="about-title" :class="sc.heading">About this build</h2>
        <VersionFooter :web-commit-sha="webCommitSha" :server-version="serverVersion" layout="detail" />
        <button v-if="canApplyUpdate" type="button" :class="sc.secondary" @click="applyUpdate">
          Refresh to load the latest version
        </button>
      </section>

      <section id="sign-out" :class="sc.card" aria-label="Sign out">
        <div :class="rowClass">
          <span :class="rowCopyClass">
            <span>Signed in as</span>
            <span :class="sc.caption">{{ session.jid }}</span>
          </span>
          <button type="button" :class="dangerClass" @click="signOutOpen = true">Sign out</button>
        </div>
      </section>
    </main>
    <CallSettingsDialog v-model:open="callSettingsOpen" />
    <ConfirmDialog
      v-model:open="signOutOpen"
      :title="`Sign out of ${session.jid}?`"
      :message="`${session.jid} is signed out on this device and its local data is removed.`"
      confirm-label="Sign out"
      destructive
      @confirm="confirmSignOut"
    />
  </div>
</template>
