<script setup lang="ts">
import { computed, useId } from "vue";
import { css } from "styled-system/css";
import { formClasses as f } from "@/components/modals/form-classes";
import { usePeoplePicker } from "@/components/modals/use-people-picker";
import PeoplePicker from "@/components/ui/PeoplePicker.vue";
import type { UserSearchResult } from "@/lib/chat-types";
import {
  accountElsewhere,
  ELSEWHERE_REFUSED_NOTE,
  INVITED_ELSEWHERE_NOTE,
  MEETING_ROOM_ACCESS_NOTE,
  onAccountServer,
  type InvitedPerson,
} from "@/lib/xmpp/meeting-room";
import type { RosterContact } from "@/lib/xmpp/types";

/**
 * The part of the event form about the event's private meeting room:
 * whether it has one, and who is invited into it. The server creates the
 * room when the event is saved and never takes it away again, so the
 * choice is fixed once the room exists.
 */
const enabled = defineModel<boolean>("enabled", { required: true });
const invited = defineModel<InvitedPerson[]>("invited", { required: true });
const props = defineProps<{
  /** The event already has its room. */
  hasRoom?: boolean;
  /** Looks people up in the account directory. Without it nobody can be invited here. */
  searchPeople?: (query: string) => Promise<UserSearchResult[]>;
  contacts?: readonly RosterContact[];
  /** Never offered: the organiser is in the room already. */
  exclude?: readonly (string | null | undefined)[];
  /**
   * The account inviting. Only people on its server are offered; where
   * `allowsVisitors`, someone on another server is added by typing their
   * full address.
   */
  accountJid?: string | null;
  /** Whether the server lets people of other communities into the room. */
  allowsVisitors?: boolean;
}>();

const helpId = useId();
const inputId = useId();
const picker = usePeoplePicker({
  searchRecipients: (query) => props.searchPeople?.(query) ?? Promise.resolve([]),
  contacts: () => props.contacts,
  exclude: () => props.exclude ?? [],
  only: (jid) => onAccountServer(jid, props.accountJid),
  typedAddress: (text) => (props.allowsVisitors ? accountElsewhere(text, props.accountJid) : null),
  active: () => enabled.value,
  picked: invited,
});
/** Someone on another server is on the list, or about to be. */
const invitesElsewhere = computed(() =>
  [...invited.value, ...picker.candidates.value].some((person) => !!accountElsewhere(person.jid, props.accountJid)));

const ui = {
  root: css({ display: "flex", flexDirection: "column", gap: "3", pt: "3", borderTop: "1px solid {colors.border.soft}" }),
  toggle: css({
    display: "inline-flex",
    alignItems: "center",
    gap: "2",
    textStyle: "label",
    color: "fg",
    cursor: "pointer",
    "& input": { width: "16px", height: "16px", margin: 0, flex: "none", accentColor: "{colors.action}" },
    "&:has(input:disabled)": { cursor: "default" },
  }),
};
</script>

<template>
  <div :class="ui.root">
    <label :class="ui.toggle">
      <input v-model="enabled" type="checkbox" :disabled="hasRoom" :aria-describedby="helpId" />
      Give this event a private meeting room
    </label>
    <p :id="helpId" :class="f.caption">{{ MEETING_ROOM_ACCESS_NOTE }}</p>
    <template v-if="enabled && searchPeople">
      <PeoplePicker
        :picker="picker"
        :input-id="inputId"
        label="Invite people"
        picked-label="People invited"
        :hint="allowsVisitors
          ? 'Search for people on this server, or type the full address of someone on another server.'
          : 'Search for people on this server, or pick from your contacts here.'"
        :none-offered="allowsVisitors
          ? 'Nobody you can invite matched. To invite someone on another server, type their full address.'
          : 'Nobody you can invite matched. Only other people on this server can be invited.'"
      />
      <p v-if="invitesElsewhere" :class="f.caption">{{ allowsVisitors ? INVITED_ELSEWHERE_NOTE : ELSEWHERE_REFUSED_NOTE }}</p>
      <p v-if="hasRoom" :class="f.caption">Someone you take off this list stays in the room until an owner removes them there.</p>
    </template>
  </div>
</template>
