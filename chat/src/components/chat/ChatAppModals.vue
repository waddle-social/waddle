<script setup lang="ts">
import { displayNameFor } from "@/lib/display-names";
import { computed, watch } from "vue";
import CreateChannelDialog from "@/components/modals/CreateChannelDialog.vue";
import WaddleSettingsDialog from "@/components/modals/WaddleSettingsDialog.vue";
import EditChannelDialog from "@/components/modals/EditChannelDialog.vue";
import NewDmDialog from "@/components/modals/NewDmDialog.vue";
import MemberManagement from "@/components/modals/MemberManagement.vue";
import RemoteCommunitiesDialog from "@/components/modals/RemoteCommunitiesDialog.vue";
import ConfirmDialog from "@/components/ui/ConfirmDialog.vue";
import type { ChatAppController } from "@/shell/chat-app-controller";
import { jidLocalpart } from "@/lib/xmpp/jid";
import { removeServerMessage } from "@/waddles/remote-community-presentation";

const props = defineProps<{
  controller: ChatAppController;
}>();

const {
  ui,
  waddles,
  remoteCommunities,
  messaging,
  members,
  displayedMembers,
  inferredMemberJids,
  displayedMemberState,
  handleNewDm,
  searchDmRecipients,
  handleCreateGroupDm,
  handleCreateChannel,
  handleUpdateChannel,
  handleDeleteChannel,
  confirmDeleteChannel,
  confirmLeaveChannel,
  handleUpdateWaddle,
  handleDeleteWaddle,
  confirmDeleteWaddle,
  handleRemoveMember,
  confirmRemoveMember,
} = props.controller;

/** The Space the remote dialog was opened to link a room into, if any. */
const linkTarget = computed(() => {
  const id = ui.linkTargetSpaceId.value;
  return id ? (waddles.sortedSpaces.value.find((space) => space.id === id) ?? null) : null;
});
async function linkRoom(roomJid: string, name: string): Promise<string | null> {
  const target = linkTarget.value;
  return target ? waddles.setSpaceLink(target.id, roomJid, name) : "That space is gone.";
}
// A failure is shown inside the dialog it happened in: start each one clean,
// and leave nothing behind for the next surface when it closes.
watch(
  [ui.showCreateChannel, ui.showEditChannel, ui.showWaddleSettings, ui.showMembers],
  () => ui.clearActionError(),
);
watch(ui.showRemoteCommunities, (open) => {
  if (!open) ui.linkTargetSpaceId.value = null;
});
watch(ui.showWaddleSettings, (open) => {
  if (!open) waddles.settingsSpaceId.value = null;
});
watch(ui.showMembers, (open) => {
  if (!open) ui.focusMemberSearch.value = false;
});
// Both show the room's waiting-room level.
watch([ui.showMembers, ui.showMobileDetails], (open) => {
  if (open.includes(true)) void waddles.refreshRoomSettings();
});
// The Space whose settings are open is gone (deleted elsewhere, or dropped by
// a reload): close, so Save and Delete have nothing to act on.
watch(
  () => ui.showWaddleSettings.value && !!waddles.settingsSpaceId.value && !waddles.settingsSpace.value,
  (gone) => {
    if (!gone) return;
    ui.confirmDeleteWaddle.value = false;
    ui.showWaddleSettings.value = false;
  },
);

/** "Remove server", asked from the sidebar's server menu. */
function confirmRemoveServer() {
  const domain = remoteCommunities.removeServerTarget.value;
  remoteCommunities.removeServerTarget.value = null;
  if (domain) void remoteCommunities.removeServer(domain);
}

/** "Add people" from a 1:1 DM: that person is already in the new group. */
const groupDmSeed = computed(() => {
  const jid = ui.groupDmSeedPeerJid.value;
  if (!jid) return null;
  const contact = props.controller.rosterContacts.contacts.value.find((c) => c.jid === jid);
  const conversation = props.controller.dmConversations.conversations.value.find((c) => c.peerJid === jid);
  return { jid, label: displayNameFor(jid) || contact?.name?.trim() || conversation?.peerUsername || jidLocalpart(jid) || jid };
});
</script>

<template>
    <!-- Dialogs -->
    <RemoteCommunitiesDialog
      v-if="waddles.federationAvailable.value"
      v-model:open="ui.showRemoteCommunities.value"
      :remote="remoteCommunities"
      :suggestions="waddles.remoteRoomSuggestions.value"
      :home-spaces="waddles.sortedSpaces.value"
      :link-target="linkTarget"
      :link-room="linkRoom"
    />
    <NewDmDialog
      v-model:open="ui.showNewDm.value"
      :search-recipients="searchDmRecipients"
      :contacts="controller.rosterContacts.contacts.value"
      :self-jid="controller.connectionStore.session?.jid ?? null"
      :seed="groupDmSeed"
      :is-submitting="waddles.isSubmitting.value"
      @submit="handleNewDm"
      @create-group="handleCreateGroupDm"
    />
    <CreateChannelDialog
      v-model:open="ui.showCreateChannel.value"
      :form="waddles.createChannelForm.value"
      :is-submitting="waddles.isSubmitting.value"
      :error="ui.actionError.value"
      :spaces="waddles.creatableSpaces.value.map((space) => ({ node: space.id, name: space.name }))"
      :can-create-space="waddles.canCreateSpaces.value"
      :default-space-node="ui.createChannelContextSpaceId.value"
      @update:form="waddles.createChannelForm.value = $event"
      @submit="handleCreateChannel"
    />

    <WaddleSettingsDialog
      v-model:open="ui.showWaddleSettings.value"
      :waddle="waddles.settingsSpace.value"
      :form="waddles.editWaddleForm.value"
      :is-submitting="waddles.isSubmitting.value"
      :error="ui.actionError.value"
      :is-owner="waddles.settingsSpace.value?.role === 'owner'"
      @image="waddles.setSpaceImage"
      @update:form="waddles.editWaddleForm.value = $event"
      @save="handleUpdateWaddle"
      @delete="handleDeleteWaddle"
    />

    <EditChannelDialog
      v-model:open="ui.showEditChannel.value"
      :channel="waddles.currentChannel.value"
      :form="waddles.editChannelForm.value"
      :is-submitting="waddles.isSubmitting.value"
      :error="ui.actionError.value"
      :access-error="waddles.channelAccessError.value"
      :spaces="waddles.sortedSpaces.value"
      :can-move-channel="waddles.canManageCurrentChannel.value"
      :can-delete="waddles.canDeleteCurrentChannel.value"
      @update:form="waddles.editChannelForm.value = $event"
      @save="handleUpdateChannel"
      @delete="handleDeleteChannel"
    />

    <MemberManagement
      v-model:open="ui.showMembers.value"
      :focus-search="ui.focusMemberSearch.value"
      :error="ui.actionError.value"
      :room-name="waddles.currentChannel.value?.name"
      :waiting-room="waddles.currentChannel.value?.waitingRoom"
      :members="displayedMembers"
      :inferred-member-jids="inferredMemberJids"
      :member-state="displayedMemberState"
      :member-query="members.memberQuery.value"
      :new-member-affiliation="members.newMemberAffiliation.value"
      :search-results="members.memberSearchResults.value"
      :is-searching="members.isSearchingUsers.value"
      :can-manage-members="waddles.canManageCurrentMembers.value"
      :home-domain="controller.selfDomain.value"
      :room-presence="messaging.roomPresence.value"
      :room-last-seen="messaging.roomLastSeen.value"
      @update:member-query="members.memberQuery.value = $event"
      @update:new-member-affiliation="members.newMemberAffiliation.value = $event"
      @add-member="members.addMember"
      @update-affiliation="members.updateMemberAffiliation"
      @remove-member="handleRemoveMember"
    />

    <!-- Confirmation dialogs -->
    <ConfirmDialog
      v-model:open="ui.confirmDeleteWaddle.value"
      title="Delete space?"
      :message="`${waddles.settingsSpace.value?.name ?? 'This space'} is permanently deleted for everyone. Its rooms are kept and no longer belong to a space.`"
      confirm-label="Delete space"
      destructive
      :loading="waddles.isSubmitting.value"
      @confirm="confirmDeleteWaddle"
    />

    <ConfirmDialog
      v-model:open="ui.confirmDeleteChannel.value"
      title="Delete room?"
      :message="`Everyone in ${waddles.currentChannel.value?.name ?? 'this room'} is removed and the room is permanently deleted for all members. This can't be undone.`"
      confirm-label="Delete room"
      destructive
      :loading="waddles.isSubmitting.value"
      @confirm="confirmDeleteChannel"
    />

    <ConfirmDialog
      v-model:open="ui.confirmLeaveChannel.value"
      title="Leave room?"
      :message="`${waddles.currentChannel.value?.name ?? 'This room'} leaves your sidebar on every device and stops notifying you. You can join it again from Browse rooms.`"
      confirm-label="Leave room"
      destructive
      :loading="waddles.isSubmitting.value"
      @confirm="confirmLeaveChannel"
    />

    <ConfirmDialog
      :open="remoteCommunities.removeServerTarget.value !== null"
      title="Remove server?"
      :message="removeServerMessage(remoteCommunities.removeServerTarget.value ?? 'this server')"
      confirm-label="Remove server"
      destructive
      @update:open="(v: boolean) => { if (!v) remoteCommunities.removeServerTarget.value = null }"
      @confirm="confirmRemoveServer"
    />

    <ConfirmDialog
      :open="ui.confirmRemoveMember.value !== null"
      title="Remove member?"
      :message="`${ui.confirmRemoveMember.value ?? 'This member'} will no longer be a member of this room. If the room is private, they can't join again until someone adds them. The room's history stays.`"
      confirm-label="Remove member"
      destructive
      @update:open="(v: boolean) => { if (!v) ui.confirmRemoveMember.value = null }"
      @confirm="confirmRemoveMember"
    />
</template>
