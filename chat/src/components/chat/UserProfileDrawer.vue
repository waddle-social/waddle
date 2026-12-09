<script setup lang="ts">
import { computed } from "vue";
import { css } from "styled-system/css";
import { kicker } from "styled-system/recipes";
import AppDrawer from "@/components/ui/AppDrawer.vue";
import MemberProfileCard from "@/components/community/pages/MemberProfileCard.vue";
import { isBotJid } from "@/lib/avatars/author-jid";
import { presenceLabel } from "@/presence/presence-label";
import type { BrowserXmppClient } from "@/lib/xmpp-client";
import type { OccupantHat, OccupantPresence } from "@/lib/xmpp-client";

const open = defineModel<boolean>("open", { required: true });

const props = defineProps<{
  username: string;
  /** Real bare JID, or "" when unknown (an anonymous room occupant). */
  jid: string;
  /** Real bare JID to show the avatar for; `null` = initials. */
  avatarJid?: string | null;
  presence?: OccupantPresence;
  presenceText?: string;
  hats?: OccupantHat[];
  isSelf?: boolean;
  xmppClient?: BrowserXmppClient | null;
}>();

const emit = defineEmits<{
  message: [];
  /** Own profile only: open Settings, where the profile is edited. */
  "edit-profile": [];
}>();

function editProfile() {
  open.value = false;
  emit("edit-profile");
}

/** The room occupant as the shared profile card takes a person. A bot's room presence says nothing, so it shows none. */
const person = computed(() => ({
  jid: props.jid,
  name: props.username,
  presence: props.presence,
  statusText: isBotJid(props.jid) ? null : (props.presenceText ?? presenceLabel("offline")),
}));

// The drawer is the frame; the profile itself is the People page's card.
const drawerWidth = css({ width: "min(88vw, 360px)" });
const kickerClass = kicker();
</script>

<template>
  <AppDrawer v-model:open="open" side="right" :width-class="drawerWidth" label="Profile drawer">
    <template #title>
      <span :class="kickerClass">Profile</span>
    </template>

    <MemberProfileCard
      embedded
      :member="person"
      :avatar-jid="avatarJid ?? null"
      :hats="hats"
      :is-self="isSelf"
      :xmpp-client="xmppClient"
      @message="emit('message')"
      @edit-profile="editProfile"
    />
  </AppDrawer>
</template>
