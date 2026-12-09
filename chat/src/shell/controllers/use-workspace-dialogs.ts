import type { Ref } from "vue";
import type { useChannelMessages } from "@/channels/messages";
import type { useWaddleDirectory } from "@/waddles/directory";
import type { useWaddleMembers } from "@/waddles/members";
import type { ChatShellState } from "@/shell/state";
import type { connectionStore as ConnectionStore } from "@/lib/connection-store";
import type { MemberSummary } from "@/lib/chat-types";
import type { NotifySettingsStore } from "@/lib/notify-settings";
import type { ExtensionRouteKey } from "@/shell/controllers/use-extension-routes";
import { jidDomainOrEmpty } from "@/lib/xmpp/jid";
import { memberIdentityLabel } from "@/waddles/remote-community-presentation";
import { toast } from "@/ui/toaster";

interface WorkspaceDialogsDeps {
  ui: ChatShellState;
  connectionStore: typeof ConnectionStore;
  waddles: ReturnType<typeof useWaddleDirectory>;
  messaging: ReturnType<typeof useChannelMessages>;
  members: ReturnType<typeof useWaddleMembers>;
  activeExtensionRouteKey: Ref<ExtensionRouteKey | null>;
  notifySettings: Pick<NotifySettingsStore, "setMembership">;
  openRooms: () => void;
}

/**
 * Workspace management dialogs: create/edit/delete
 * room and Space flows, and member-removal confirmation.
 */
export function useWorkspaceDialogs(deps: WorkspaceDialogsDeps) {
  const { ui, connectionStore, waddles, messaging, members, activeExtensionRouteKey, notifySettings, openRooms } = deps;

  function openCreateChannelDialog(spaceId: string | null = null) {
    ui.createChannelContextSpaceId.value = spaceId;
    waddles.prepareCreateChannelForContext(spaceId);
    ui.showCreateChannel.value = true;
  }

  async function handleCreateChannel() {
    const created = await waddles.createChannel();
    if (!created) return;
    ui.showCreateChannel.value = false;
    ui.createChannelContextSpaceId.value = null;
    if (created.intent === "space") {
      // Space-only: topology reloaded, no room to load - leave channel unselected.
      toast({ title: `${created.spaceName} created`, description: "Add its first room from the space's menu." });
      return;
    }
    // MUC was created (muc / space-muc / space-with-muc): select and load messages.
    ui.activePage.value = "chat";
    activeExtensionRouteKey.value = null;
    messaging.clearMessages();
    await messaging.loadMessages(waddles.currentChannel.value?.spaceId ?? "", created.channelId);
  }

  /** Save the room's edits, then move it to `targetSpaceId` when that is another Space. */
  async function handleUpdateChannel(targetSpaceId?: string | null) {
    const channel = waddles.currentChannel.value;
    if (!(await waddles.updateChannel())) return;
    if (channel && targetSpaceId && targetSpaceId !== channel.spaceId) {
      if (!(await waddles.moveChannelToSpace(channel.id, targetSpaceId))) return;
    }
    ui.showEditChannel.value = false;
  }

  async function handleDeleteChannel() {
    ui.confirmDeleteChannel.value = true;
  }

  async function confirmDeleteChannel() {
    ui.confirmDeleteChannel.value = false;
    if (!(await waddles.deleteChannel())) return;
    ui.showEditChannel.value = false;
    if (waddles.activeChannelId.value) {
      messaging.clearMessages();
      await messaging.loadMessages(waddles.currentChannel.value?.spaceId ?? "", waddles.activeChannelId.value);
    }
  }

  function handleLeaveChannel() {
    ui.confirmLeaveChannel.value = true;
  }

  async function confirmLeaveChannel() {
    ui.confirmLeaveChannel.value = false;
    const name = waddles.currentChannel.value?.name;
    if (!(await waddles.leaveChannel(notifySettings))) return;
    toast({ title: `You left ${name ?? "the room"}`, description: "Join it again from Browse rooms." });
    messaging.clearMessages();
    if (waddles.activeChannelId.value) {
      await messaging.loadMessages(waddles.currentChannel.value?.spaceId ?? "", waddles.activeChannelId.value);
    } else {
      // That was the last room the user was in.
      openRooms();
    }
  }

  /** Join a room the user left again; the caller opens it. */
  function rejoinChannel(channelId: string): Promise<boolean> {
    return waddles.rejoinChannel(channelId, notifySettings);
  }

  /** Open the Space settings dialog for the Space `spaceId`. */
  function openSpaceSettings(spaceId: string) {
    waddles.settingsSpaceId.value = spaceId;
    ui.showWaddleSettings.value = true;
  }

  async function handleUpdateWaddle() {
    if (await waddles.updateWaddle()) ui.showWaddleSettings.value = false;
  }

  async function handleDeleteWaddle() {
    ui.confirmDeleteWaddle.value = true;
  }

  async function confirmDeleteWaddle() {
    ui.confirmDeleteWaddle.value = false;
    if (!(await waddles.deleteWaddle())) return;
    ui.showWaddleSettings.value = false;
    if (waddles.activeChannelId.value) {
      messaging.clearMessages();
      await messaging.loadMessages(waddles.currentChannel.value?.spaceId ?? "", waddles.activeChannelId.value);
    }
  }

  let pendingRemoveMember: MemberSummary | null = null;

  function handleRemoveMember(member: MemberSummary) {
    pendingRemoveMember = member;
    ui.confirmRemoveMember.value = memberIdentityLabel(
      member,
      jidDomainOrEmpty(connectionStore.session?.jid ?? ""),
    );
  }

  async function confirmRemoveMember() {
    if (pendingRemoveMember) {
      const member = pendingRemoveMember;
      pendingRemoveMember = null;
      ui.confirmRemoveMember.value = null;
      await members.removeMember(member);
    }
  }

  function openChannelEdit() {
    if (waddles.currentChannel.value) {
      ui.showEditChannel.value = true;
      void waddles.loadChannelAccessSettings();
    }
  }

  return {
    openCreateChannelDialog,
    handleCreateChannel,
    handleUpdateChannel,
    handleDeleteChannel,
    confirmDeleteChannel,
    handleLeaveChannel,
    confirmLeaveChannel,
    rejoinChannel,
    openSpaceSettings,
    handleUpdateWaddle,
    handleDeleteWaddle,
    confirmDeleteWaddle,
    handleRemoveMember,
    confirmRemoveMember,
    openChannelEdit,
  };
}
