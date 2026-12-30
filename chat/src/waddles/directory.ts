import { ref, computed, watch, type Ref } from "vue";
import type { SpaceSummary, ChannelSummary, GroupDmSummary, MemberSummary, RoomBotSummary } from "@/lib/chat-types";
import type { WaddleSession } from "@/lib/server-auth";
import type { BrowserXmppClient } from "@/lib/xmpp-client";
import type { RemoteRoomSuggestion, UnavailableRemoteRoom } from "@/lib/xmpp/types";
import type { CommunityFormData, CreateFormData, ChannelEditFormData, CreateChannelResult, MucAccessFormData } from "@/lib/chat-ui";
import { defaultCreateForm, defaultCreateFormForContext } from "@/lib/chat-ui";
import {
  configureMucRoom,
  configureSpaceNode,
  deleteSpaceNode,
  destroyMucRoom,
  fetchMucRoomAccess,
  createMucRoom,
  createSpaceNode,
  publishSpaceImage,
  retractSpaceImage,
  createMucInSpace,
  createSpaceWithMuc,
  moveMucToSpace,
  publishSpaceLink,
  retractSpaceLink,
} from "@/lib/xmpp/protocol-helpers";
import { stanzaErrorContext } from "@/lib/xmpp/stanza-error-context";
import { discoverRoomSettings, mucServiceDomain, spacesServiceDomain } from "@/lib/xmpp/discovery";
import type { SpaceImageKind } from "@/lib/xmpp/space-images";
import { bareJidKey, barePeerJid, jidLocalpart } from "@/lib/xmpp/jid";
import { occupantJidDirectory } from "@/lib/avatars/author-jid";
import { roomConversationKind, type NotifySettingsStore } from "@/lib/notify-settings";

interface LoadSpaceOptions {
  loadStructure?: boolean;
}

interface LoadStructureOptions {
  /** When true, skip auto-selection of any channel and set activeChannelId to null. */
  noChannelSelect?: boolean;
}

/** Shown when a room was left or joined but the server cannot store the bookmark for the other devices. */
const BOOKMARK_UNSUPPORTED_NOTE =
  "Done here, but this server can't save it for your other devices, so they (and this device at its next sign-in) may still show the room as before.";

export type MemberLoadState = "idle" | "loading" | "ready" | "unavailable";

/** The access fields of a create or edit form as owner-form parameters. */
function mucAccessParams(form: MucAccessFormData) {
  return {
    ...(form.is_public !== undefined ? { isPublic: form.is_public } : {}),
    ...(form.members_only !== undefined ? { membersOnly: form.members_only } : {}),
    ...(form.password?.trim() ? { password: form.password } : {}),
  };
}

export function useWaddleDirectory(
  xmppClient: Ref<BrowserXmppClient | null>,
  session: Ref<WaddleSession | null>,
  normalizeError: (v: unknown) => string,
  actionError: Ref<string>,
  clearActionError: () => void,
) {
  const waddles = ref<SpaceSummary[]>([]);
  const channels = ref<ChannelSummary[]>([]);
  const groupDms = ref<GroupDmSummary[]>([]);
  const members = ref<MemberSummary[]>([]);
  const memberLoadState = ref<MemberLoadState>("idle");
  /** Bots the server declares per room: they hold no affiliation, so `members` never has them. */
  const botsByChannelId = ref<Record<string, RoomBotSummary[]>>({});
  const serverRole = ref<SpaceSummary["role"]>(null);
  const mucServiceJid = ref<string | null>(null);
  const spacesServiceJid = ref<string | null>(null);
  /**
   * Whether this deployment hosts rooms for the account's domain. An
   * identity-only tenant answers disco with no MUC service; creating a room
   * there can only fail, so the client offers none. Stays true until a
   * discovery that read the server's items says otherwise.
   */
  const homeHostsRooms = ref(true);
  /** The home MUC service as discovered; `null` until a discovery found it. */
  const homeMucService = ref<string | null>(null);
  /**
   * The components the home server lists as its own, from the last
   * discovery that could read that list; `null` before any did.
   */
  const homeComponents = ref<string[] | null>(null);
  /**
   * Whether the home server federates (it lists `urn:waddle:s2s:0`). Kept
   * from the last discovery that could read it.
   */
  const federationAvailable = ref(false);
  /** Whether meeting rooms take people of other communities the home server runs, kept the same way. */
  const meetingVisitorsAllowed = ref(false);
  /** Rooms on other servers that home Spaces list, offered as suggestions only. */
  const remoteRoomSuggestions = ref<RemoteRoomSuggestion[]>([]);
  /** The user's bookmarks of rooms on other servers while the home server does not federate. */
  const unavailableRemoteRooms = ref<UnavailableRemoteRoom[]>([]);

  const activeChannelId: Ref<string | null> = ref(null);
  const selectedSpaceId: Ref<string | null> = ref(null);

  const isLoadingStructure = ref(false);
  const hasLoadedStructure = ref(false);
  const isSubmitting = ref(false);

  let clientGeneration = 0;
  let spaceRequestId = 0;
  let structureRequestId = 0;
  let memberRequestId = 0;
  let botRequestId = 0;
  let selectionRequestId = 0;
  const memberSnapshotsByChannelId = new Map<string, MemberSummary[]>();

  // Count every change, including leaving and returning before Vue's next tick.
  watch(activeChannelId, (id) => {
    if (id && xmppClient.value?.isRoomIdAmbiguous?.(id)) activeChannelId.value = null;
    selectionRequestId++;
    memberRequestId++;
  }, { flush: "sync" });

  function quarantineChannel(channelId: string) {
    channels.value = channels.value.filter((channel) => channel.id !== channelId);
    groupDms.value = groupDms.value.filter((channel) => channel.id !== channelId);
    memberSnapshotsByChannelId.delete(channelId);
    const { [channelId]: _discard, ...remainingBots } = botsByChannelId.value;
    botsByChannelId.value = remainingBots;
    if (activeChannelId.value === channelId) {
      activeChannelId.value = null;
      selectedSpaceId.value = null;
      memberRequestId++;
      botRequestId++;
      members.value = [];
      memberLoadState.value = "idle";
      actionError.value = "This room has conflicting addresses. Reload after correcting the room directory.";
    }
  }

  const editWaddleForm = ref<CommunityFormData>({
    name: "",
    description: "",
    is_public: true,
  });

  /** The Space the settings dialog is open for; the current Space when unset (preview). */
  const settingsSpaceId = ref<string | null>(null);

  const createChannelForm = ref<CreateFormData>(defaultCreateForm());

  const editChannelForm = ref<ChannelEditFormData>({
    name: "",
    description: "",
    position: 0,
  });
  /** Why the open room's access settings are not shown; empty once they loaded. */
  const channelAccessError = ref("");

  const currentChannel = computed(
    () => channels.value.find((c) => c.id === activeChannelId.value) ?? null,
  );
  const activeSpaceId = computed(() => currentChannel.value?.spaceId ?? selectedSpaceId.value);
  const currentSpace = computed(() =>
    activeSpaceId.value
      ? waddles.value.find((w) => w.id === activeSpaceId.value) ?? null
      : null,
  );
  const isEmptyDeployment = computed(() =>
    waddles.value.length === 0 && channels.value.length === 0 && !isLoadingStructure.value,
  );

  const roomBots = computed(() => botsByChannelId.value[activeChannelId.value ?? ""] ?? []);

  const currentRole = computed(() => {
    // A room outside any space has roles too: the account's own affiliation in it.
    if (!session.value) return null;
    return (
      members.value.find((m) => m.jid === barePeerJid(session.value!.jid))?.affiliation ??
      currentSpace.value?.role ??
      null
    );
  });
  const currentSpaceRole = computed(() => currentSpace.value?.role ?? null);

  const sortedSpaces = computed(() =>
    [...waddles.value].sort((a, b) =>
      a.name.localeCompare(b.name, undefined, { sensitivity: "base" }),
    ),
  );

  const byPosition = (a: ChannelSummary, b: ChannelSummary) =>
    (a.position ?? 0) - (b.position ?? 0) ||
    a.name.localeCompare(b.name, undefined, { sensitivity: "base" });

  /** The rooms the user is in: everything that lists rooms but Browse rooms. */
  const sortedChannels = computed(() =>
    channels.value.filter((channel) => !channel.isGroupDm && !channel.hasLeft).sort(byPosition),
  );

  /** A room on the home server the user is in; rooms elsewhere are left from the remote dialog. */
  const canLeaveCurrentChannel = computed(() => {
    const channel = currentChannel.value;
    return !!channel?.jid && !channel.remoteHost && !channel.isGroupDm;
  });

  /** Home rooms the user left, which Browse rooms offers to join again. */
  const leftChannels = computed(() =>
    channels.value.filter((channel) => !channel.isGroupDm && channel.hasLeft).sort(byPosition),
  );

  function markChannelLeft(channelId: string, left: boolean) {
    channels.value = channels.value.map((channel) =>
      channel.id !== channelId
        ? channel
        : left
          ? { ...channel, hasLeft: true }
          : (({ hasLeft: _left, ...rest }) => rest)(channel));
  }

  const sortedMembers = computed(() => {
    const order = { owner: 0, admin: 1, member: 2, outcast: 3, none: 4 } as const;
    return [...members.value].sort(
      (a, b) =>
        (order[a.affiliation] ?? 4) - (order[b.affiliation] ?? 4) ||
        a.username.localeCompare(b.username, undefined, { sensitivity: "base" }),
    );
  });

  const canManageCommunity = computed(() =>
    ["owner"].includes(serverRole.value ?? "") ||
    ["owner"].includes(currentSpaceRole.value ?? currentRole.value ?? ""),
  );

  /**
   * Whether the account may create rooms here. The server grants room
   * creation (`create_muc`) to its owner only, in or outside a space, so a
   * space owner is not offered an action the server would refuse. It does
   * not depend on what is selected.
   */
  const canManageChannels = computed(() => homeHostsRooms.value && serverRole.value === "owner");

  /** Whether the account may create rooms in one space, judged by that space's own role rather than the current one. */
  function canManageChannelsIn(spaceId: string): boolean {
    const role = waddles.value.find((space) => space.id === spaceId)?.role;
    return homeHostsRooms.value && (serverRole.value === "owner" || role === "owner");
  }

  /**
   * Whether the account may create spaces, and rooms outside any space: the
   * server grants both (`create_space`, `create_muc`) to its owner only.
   */
  const canCreateSpaces = computed(() => homeHostsRooms.value && serverRole.value === "owner");

  /** The spaces the create dialog offers: every space for the server owner, the only account that may create rooms. */
  const creatableSpaces = computed(() => (canManageChannels.value ? sortedSpaces.value : []));

  /**
   * Whether the selected room is hosted by another server, as discovery
   * placed it. Its settings belong to that server: a role on this
   * deployment, or on one of its Spaces, is no standing in it.
   */
  const currentChannelIsRemote = computed(() => !!currentChannel.value?.remoteHost);

  /** Whether the account owns the selected room, the standing XEP-0045 asks for to destroy it. */
  const canDeleteCurrentChannel = computed(() =>
    !currentChannelIsRemote.value &&
    !!session.value &&
    members.value.find((m) => m.jid === barePeerJid(session.value!.jid))?.affiliation === "owner",
  );

  /**
   * Editing and moving the selected room: the server's owner, or the owner
   * of the room's space (of the room itself when it is in none), in a room
   * of this deployment.
   */
  const canManageCurrentChannel = computed(() =>
    homeHostsRooms.value &&
    !currentChannelIsRemote.value &&
    !!currentChannel.value && (
      serverRole.value === "owner" ||
      (currentSpaceRole.value ?? currentRole.value) === "owner"
    ),
  );

  /** Whether Room settings has anything for the account: editing the room, or deleting it. */
  const canOpenRoomSettings = computed(() =>
    canManageCurrentChannel.value || canDeleteCurrentChannel.value,
  );

  const canManageMembers = computed(() =>
    ["owner", "admin"].includes(currentRole.value ?? ""),
  );

  /**
   * Member controls for the selected room: a member manager, in a room of
   * this deployment. Who holds what in a room on another server is that
   * server's to change.
   */
  const canManageCurrentMembers = computed(() =>
    canManageMembers.value && !currentChannelIsRemote.value,
  );

  /**
   * The Space whose settings are open: the one `settingsSpaceId` names, or
   * the selected one when no id was given. A named Space that is gone is
   * null, never another Space, so Save and Delete cannot retarget.
   */
  const settingsSpace = computed(() =>
    settingsSpaceId.value
      ? (waddles.value.find((w) => w.id === settingsSpaceId.value) ?? null)
      : currentSpace.value,
  );

  // Seeded when the settings target changes — the dialog opening for a Space,
  // or closing (the id clears), which drops a cancelled edit — not on every
  // structure reload, which would wipe unsaved typing.
  watch([settingsSpaceId, () => settingsSpace.value?.id], () => {
    const w = settingsSpace.value;
    if (w) {
      editWaddleForm.value = {
        name: w.name,
        description: w.description ?? "",
        is_public: w.is_public ?? true,
      };
    }
  });

  watch(currentChannel, (c) => {
    if (c) {
      selectedSpaceId.value = c.spaceId ?? null;
      editChannelForm.value = {
        name: c.name,
        description: c.description ?? "",
        position: c.position ?? 0,
        pinPermission: c.pinPermission,
      };
    }
  });

  function resetForms() {
    createChannelForm.value = defaultCreateForm();
  }

  watch(xmppClient, (client, previous, onCleanup) => {
    // Local IDs and their cached roles belong to one client lifetime.
    // Clear before a replacement can select the same ID at another address.
    if (previous !== undefined && previous !== client) clearData();
    if (!client) return;
    const unsubscribe = client.onRoomIdAmbiguous?.(quarantineChannel);
    // Every discovery that learns the home services, a background retry's
    // included, updates them here: they decide which rooms and senders are
    // of this deployment (and so whose media loads).
    const unsubscribeHome = client.onHomeServicesChanged?.((services) => {
      if (services.mucService) homeMucService.value = services.mucService;
      if (services.components) homeComponents.value = [...services.components];
    });
    const unsubscribeNick = client.addOwnOccupantNickHandler?.((roomJid, nick) => {
      if (nick) client.joinedRemoteRoomFeatures?.(roomJid);
    });
    const unsubscribeFeatures = client.onRemoteRoomFeaturesChanged?.((roomJid, features) => {
      const channel = channels.value.find((c) => c.remoteHost && c.jid && bareJidKey(c.jid) === roomJid);
      if (channel) channel.features = features;
    });
    const unsubscribeSettings = client.onRoomSettingsChanged?.((roomJid) => void refreshRoomSettings(roomJid));
    onCleanup(() => {
      unsubscribeSettings?.();
      unsubscribeNick?.();
      unsubscribeFeatures?.();
      unsubscribe?.();
      unsubscribeHome?.();
    });
    for (const id of client.listAmbiguousRoomIds?.() ?? []) quarantineChannel(id);
  }, { immediate: true, flush: "sync" });

  function beginMemberLoad(channelId: string) {
    memberLoadState.value = "loading";
    members.value = memberSnapshotsByChannelId.get(channelId) ?? [];
  }

  function completeMemberLoad(channelId: string, freshMembers: MemberSummary[]) {
    memberSnapshotsByChannelId.set(channelId, freshMembers);
    members.value = freshMembers;
    memberLoadState.value = "ready";
  }

  function failMemberLoad(channelId: string, error: unknown) {
    console.warn("Unable to load room members", error);
    members.value = memberSnapshotsByChannelId.get(channelId) ?? members.value;
    memberLoadState.value = "unavailable";
  }

  async function reloadRoomBots(channelId: string, roomJid?: string): Promise<void> {
    if (!xmppClient.value) return;
    const requestId = ++botRequestId;
    try {
      const bots = await xmppClient.value.listRoomBots(channelId, { roomJid });
      if (requestId !== botRequestId || xmppClient.value?.isRoomIdAmbiguous?.(channelId)) return;
      occupantJidDirectory.recordBots(bots.map((bot) => bot.jid));
      botsByChannelId.value = { ...botsByChannelId.value, [channelId]: bots };
    } catch (e) {
      console.warn("Unable to load room bots", e);
    }
  }

  /** A bot-hatted occupant of the focused room that the room's declared bot list lacks: ask the server again. */
  function reloadRoomBotsIfUnlisted(roomJid: string, botJid: string) {
    const channel = currentChannel.value;
    const bare = (jid: string) => barePeerJid(jid).toLowerCase();
    if (!channel?.jid || bare(channel.jid) !== bare(roomJid)) return;
    if (roomBots.value.some((bot) => bare(bot.jid) === bare(botJid))) return;
    void reloadRoomBots(channel.id, channel.jid);
  }

  /** Bots that first posted while we were offline: reload the focused room's list after a reconnect. */
  function reloadFocusedRoomBots() {
    const channel = currentChannel.value;
    if (channel) void reloadRoomBots(channel.id, channel.jid);
  }

  function prepareCreateChannelForContext(spaceId: string | null = currentSpace.value?.id ?? null) {
    // Without a space to start from, an account that may not create a room
    // outside one starts in the first space it may create rooms in.
    createChannelForm.value = defaultCreateFormForContext(
      spaceId ?? (canCreateSpaces.value ? null : creatableSpaces.value[0]?.id ?? null),
    );
  }

  async function loadStructure(preferredChannelId?: string | null, opts?: LoadStructureOptions): Promise<string | null> {
    if (!xmppClient.value) return null;

    const requestId = ++structureRequestId;
    const selectionId = selectionRequestId;
    isLoadingStructure.value = true;
    clearActionError();

    try {
      const topology = await xmppClient.value.discoverTopology();

      if (requestId !== structureRequestId) {
        return null;
      }

      serverRole.value = topology.serverRole ?? null;
      mucServiceJid.value = topology.services?.muc ?? null;
      spacesServiceJid.value = topology.services?.spaces ?? null;
      homeHostsRooms.value = !(topology.services?.components && !topology.services.mucDiscovered);
      if (topology.services?.muc && topology.services.mucDiscovered) {
        homeMucService.value = topology.services.muc;
      }
      if (topology.services?.components) homeComponents.value = topology.services.components;
      if (typeof topology.federation === "boolean") federationAvailable.value = topology.federation;
      if (typeof topology.meetingVisitors === "boolean") meetingVisitorsAllowed.value = topology.meetingVisitors;
      remoteRoomSuggestions.value = topology.remoteRoomSuggestions ?? [];
      unavailableRemoteRooms.value = topology.unavailableRemoteRooms ?? [];
      const discoveredSpaces = topology.spaces.map((space) => ({
        id: space.id,
        ...(space.serviceJid ? { serviceJid: space.serviceJid } : {}),
        name: space.name,
        ...(space.description ? { description: space.description } : {}),
        role: space.role ?? null,
        ...(space.avatarUrl ? { avatarUrl: space.avatarUrl } : {}),
        ...(space.bannerUrl ? { bannerUrl: space.bannerUrl } : {}),
      }) satisfies SpaceSummary);
      waddles.value = discoveredSpaces;

      const allRooms: ChannelSummary[] = topology.rooms
        .filter((room) => !xmppClient.value?.isRoomIdAmbiguous?.(room.id))
        .map((c) => ({
        id: c.id,
        name: c.name,
        jid: c.jid,
        spaceId: c.spaceId,
        channel_type: c.channelType,
        position: c.position,
        features: c.remoteHost && c.jid ? xmppClient.value?.joinedRemoteRoomFeatures?.(c.jid) : c.features,
        isGroupDm: c.isGroupDm,
        // #422: hydrated from the room's disco-info extended form so
        // non-owners get correct Pin action visibility without owner
        // affiliation.
        ...(c.pinPermission ? { pinPermission: c.pinPermission } : {}),
        ...(c.waitingRoom ? { waitingRoom: c.waitingRoom } : {}),
        ...(c.archived ? { archived: true } : {}),
        ...(c.remoteHost ? { remoteHost: c.remoteHost } : {}),
        ...(c.hasLeft ? { hasLeft: true } : {}),
      }));

      const channelList = allRooms.filter((channel) => !channel.isGroupDm);
      groupDms.value = allRooms
        .filter((channel): channel is ChannelSummary & { jid: string } => !!channel.isGroupDm && !!channel.jid)
        .map((channel) => ({
          id: channel.id,
          roomJid: channel.jid,
          name: channel.name,
          position: channel.position,
          features: channel.features,
          pinPermission: channel.pinPermission,
          autojoin: topology.rooms.find((room) => room.jid === channel.jid)?.autojoin,
        }));
      channels.value = allRooms;
      hasLoadedStructure.value = true;

      // Refresh the directory without restoring a selection the user has left.
      if (selectionId !== selectionRequestId) return null;

      if (opts?.noChannelSelect) {
        activeChannelId.value = null;
        selectedSpaceId.value = null;
        members.value = [];
        memberLoadState.value = "idle";
        resetForms();
        return null;
      }

      // A room the user left is opened only by joining it again.
      const openable = allRooms.filter((c) => !c.hasLeft);
      const nextChannelId =
        preferredChannelId && openable.some((c) => c.id === preferredChannelId)
          ? preferredChannelId
          : activeChannelId.value && openable.some((c) => c.id === activeChannelId.value)
            ? activeChannelId.value
            : channelList.find((c) => !c.hasLeft && (c.id === "chat" || c.name.toLowerCase() === "chat"))?.id
              ?? channelList.find((c) => !c.hasLeft)?.id ?? null;

      activeChannelId.value = nextChannelId;
      const nextChannel = allRooms.find((channel) => channel.id === nextChannelId);
      selectedSpaceId.value = nextChannel ? nextChannel.spaceId ?? null : selectedSpaceId.value;
      if (nextChannelId && xmppClient.value) {
        const memberReqId = ++memberRequestId;
        beginMemberLoad(nextChannelId);
        void reloadRoomBots(nextChannelId, nextChannel?.jid);
        try {
          const freshMembers = await xmppClient.value.listRoomMembers(nextChannelId, { roomJid: nextChannel?.jid });
          if (requestId === structureRequestId && memberReqId === memberRequestId) {
            completeMemberLoad(nextChannelId, freshMembers);
          }
        } catch (e) {
          if (requestId === structureRequestId && memberReqId === memberRequestId) {
            failMemberLoad(nextChannelId, e);
          }
        }
      } else {
        members.value = [];
        memberLoadState.value = "idle";
      }
      if (requestId !== structureRequestId) return null;
      resetForms();
      return nextChannelId;
    } catch (e) {
      if (requestId === structureRequestId) {
        actionError.value = normalizeError(e);
      }
      return null;
    } finally {
      if (requestId === structureRequestId) {
        isLoadingStructure.value = false;
      }
    }
  }

  async function loadSpace(
    options: LoadSpaceOptions = {},
  ) {
    const requestId = ++spaceRequestId;
    clearActionError();

    if (requestId !== spaceRequestId) return null;

    if (options.loadStructure !== false) {
      return loadStructure();
    } else {
      return null;
    }
  }

  async function reloadChannelMembers(channelId: string): Promise<void> {
    if (!xmppClient.value) return;
    xmppClient.value.assertRoomIdAvailable?.(channelId);

    const channel = channels.value.find((c) => c.id === channelId);
    const requestId = ++memberRequestId;
    beginMemberLoad(channelId);
    void reloadRoomBots(channelId, channel?.jid);

    try {
      const freshMembers = await xmppClient.value.listRoomMembers(channelId, { roomJid: channel?.jid });
      if (requestId !== memberRequestId || xmppClient.value?.isRoomIdAmbiguous?.(channelId)) return;
      completeMemberLoad(channelId, freshMembers);
    } catch (e) {
      if (requestId === memberRequestId) {
        failMemberLoad(channelId, e);
      }
    }
  }

  /** An owner request on the Space whose settings are open; resolves to whether it went through. */
  async function runSpaceOwnerRequest(
    request: (agent: NonNullable<BrowserXmppClient["agent"]>, spacesService: string, space: SpaceSummary) => Promise<void>,
  ): Promise<boolean> {
    const generation = clientGeneration;
    const agent = xmppClient.value?.agent;
    const sess = session.value;
    const space = settingsSpace.value;
    if (!agent || !sess || !space) {
      actionError.value = "XMPP session is not ready.";
      return false;
    }
    isSubmitting.value = true;
    clearActionError();
    try {
      await request(agent, space.serviceJid ?? spacesServiceJid.value ?? spacesServiceDomain(sess.jid), space);
      if (generation !== clientGeneration) return false;
      await loadStructure();
      return generation === clientGeneration;
    } catch (error) {
      if (generation === clientGeneration) actionError.value = normalizeError(error);
      return false;
    } finally {
      if (generation === clientGeneration) isSubmitting.value = false;
    }
  }

  /** Save the Space's name and description; only what changed is sent. */
  async function updateWaddle(): Promise<boolean> {
    const title = editWaddleForm.value.name.trim();
    const description = editWaddleForm.value.description.trim();
    const space = settingsSpace.value;
    if (!title || !space) return false;
    const changes = {
      ...(title !== space.name ? { title } : {}),
      ...(description !== (space.description ?? "") ? { description } : {}),
    };
    if (Object.keys(changes).length === 0) return true;
    return runSpaceOwnerRequest((agent, service, target) => configureSpaceNode(agent, service, target.id, changes));
  }

  /**
   * Publish the avatar or banner of the Space whose settings are open:
   * upload the image to the home server, then publish its XEP-0503 item.
   * `file` null retracts it.
   */
  async function setSpaceImage(kind: SpaceImageKind, file: File | null): Promise<boolean> {
    const generation = clientGeneration;
    const client = xmppClient.value;
    const sess = session.value;
    const space = settingsSpace.value;
    if (!client?.agent || !sess || !space) {
      actionError.value = "XMPP session is not ready.";
      return false;
    }
    if (file && !file.type.startsWith("image/")) {
      actionError.value = "Choose an image file.";
      return false;
    }
    const spacesService = space.serviceJid ?? spacesServiceJid.value ?? spacesServiceDomain(sess.jid);
    isSubmitting.value = true;
    try {
      if (file) {
        const uploaded = await client.uploadStoryMedia(file);
        const hash = await crypto.subtle.digest("SHA-1", await file.arrayBuffer());
        const id = Array.from(new Uint8Array(hash), (byte) => byte.toString(16).padStart(2, "0")).join("");
        await publishSpaceImage(client.agent, spacesService, space.id, kind, {
          url: uploaded.url,
          type: uploaded.contentType,
          bytes: uploaded.size,
          id,
        });
      } else {
        await retractSpaceImage(client.agent, spacesService, space.id, kind);
      }
      if (generation !== clientGeneration) return false;
      await loadStructure();
      return generation === clientGeneration;
    } catch (error) {
      if (generation === clientGeneration) actionError.value = normalizeError(error);
      return false;
    } finally {
      if (generation === clientGeneration) isSubmitting.value = false;
    }
  }

  /** Delete the Space whose settings are open. Its rooms are the server's to keep or drop. */
  async function deleteWaddle(): Promise<boolean> {
    return runSpaceOwnerRequest((agent, service, target) => deleteSpaceNode(agent, service, target.id));
  }

  async function createChannel(): Promise<CreateChannelResult | undefined> {
    const generation = clientGeneration;
    const form = createChannelForm.value;
    if (!xmppClient.value || !session.value) return undefined;

    const xmppAgent = xmppClient.value.agent;
    if (!xmppAgent) {
      actionError.value = "XMPP connection not available";
      return undefined;
    }

    const mucService = mucServiceJid.value ?? mucServiceDomain(session.value.jid);
    const spacesService = spacesServiceJid.value ?? spacesServiceDomain(session.value.jid);
    const nick = session.value.username;

    isSubmitting.value = true;
    clearActionError();

    try {
      if (form.intent === "muc") {
        if (!form.name.trim()) return undefined;

        const { roomJid } = await createMucRoom(xmppAgent, mucService, {
          roomLocalpart: form.name.trim().toLowerCase().replace(/\s+/g, "-"),
          nick,
          name: form.name.trim(),
          description: form.description.trim() || undefined,
          mucType: form.muc_type,
          ...mucAccessParams(form),
        });

        if (generation !== clientGeneration) return undefined;
        const channelId = jidLocalpart(roomJid);
        createChannelForm.value = defaultCreateForm();
        await loadStructure(channelId);
        if (generation !== clientGeneration) return undefined;
        return {
          intent: "muc",
          channelId,
          channelJid: roomJid,
          channelName: form.name.trim(),
          channelType: form.muc_type,
        } satisfies CreateChannelResult;
      }

      if (form.intent === "space") {
        if (!form.name.trim()) return undefined;

        const { node } = await createSpaceNode(xmppAgent, spacesService, {
          name: form.name.trim(),
          description: form.description.trim() || undefined,
        });

        if (generation !== clientGeneration) return undefined;
        createChannelForm.value = defaultCreateForm();
        await loadStructure(null, { noChannelSelect: true });
        if (generation !== clientGeneration) return undefined;
        selectedSpaceId.value = node;
        return {
          intent: "space",
          spaceId: node,
          spaceName: form.name.trim(),
        } satisfies CreateChannelResult;
      }

      if (form.intent === "space-muc") {
        if (!form.name.trim() || !form.space_node.trim()) return undefined;

        const spaceNode = form.space_node;
        const { roomJid } = await createMucInSpace(xmppAgent, mucService, spacesService, {
          roomLocalpart: form.name.trim().toLowerCase().replace(/\s+/g, "-"),
          nick,
          name: form.name.trim(),
          description: form.description.trim() || undefined,
          mucType: form.muc_type,
          spaceNode,
          ...mucAccessParams(form),
        });

        if (generation !== clientGeneration) return undefined;
        const channelId = jidLocalpart(roomJid);
        createChannelForm.value = defaultCreateForm();
        await loadStructure(channelId);
        if (generation !== clientGeneration) return undefined;
        return {
          intent: "space-muc",
          channelId,
          channelJid: roomJid,
          channelName: form.name.trim(),
          channelType: form.muc_type,
          spaceNode,
        } satisfies CreateChannelResult;
      }

      if (form.intent === "space-with-muc") {
        if (!form.space_name.trim() || !form.muc_name.trim()) return undefined;

        const { roomJid, spaceNode } = await createSpaceWithMuc(
          xmppAgent,
          mucService,
          spacesService,
          {
            spaceName: form.space_name.trim(),
            spaceDescription: form.space_description.trim() || undefined,
            roomLocalpart: form.muc_name.trim().toLowerCase().replace(/\s+/g, "-"),
            nick,
            mucName: form.muc_name.trim(),
            mucDescription: form.muc_description.trim() || undefined,
            mucType: form.muc_type,
            ...mucAccessParams(form),
          },
        );

        if (generation !== clientGeneration) return undefined;
        const channelId = jidLocalpart(roomJid);
        createChannelForm.value = defaultCreateForm();
        await loadStructure(channelId);
        if (generation !== clientGeneration) return undefined;
        return {
          intent: "space-with-muc",
          channelId,
          channelJid: roomJid,
          channelName: form.muc_name.trim(),
          channelType: form.muc_type,
          spaceNode,
        } satisfies CreateChannelResult;
      }

      return undefined;
    } catch (e) {
      if (generation === clientGeneration) actionError.value = normalizeError(e);
      return undefined;
    } finally {
      if (generation === clientGeneration) isSubmitting.value = false;
    }
  }

  async function updateChannel(): Promise<boolean> {
    const generation = clientGeneration;
    const channel = currentChannel.value;
    if (!channel?.jid) {
      actionError.value = "This room can't be edited: its address is unknown.";
      return false;
    }
    const client = xmppClient.value;
    if (!client?.agent) {
      actionError.value = "XMPP session is not ready.";
      return false;
    }
    isSubmitting.value = true;
    const typed = editChannelForm.value.description;
    // The rooms list names no description. Sent only when changed, a save
    // before the owner form was read does not erase the room's.
    const description = typed !== (channel.description ?? "") ? typed.trim() : undefined;
    try {
      client.assertRoomIdAvailable?.(channel.id);
      await configureMucRoom(client.agent, channel.jid, {
        name: editChannelForm.value.name.trim(),
        description,
        pinPermission: editChannelForm.value.pinPermission,
        waitingRoom: editChannelForm.value.newWaitingRoom,
        ...mucAccessParams(editChannelForm.value),
        removePassword: editChannelForm.value.remove_password,
      });
      if (generation !== clientGeneration) return false;
      // The secret is write-only: drop it and show the room's new state.
      if (editChannelForm.value.password_protected !== undefined) {
        editChannelForm.value = {
          ...editChannelForm.value,
          password: "",
          remove_password: false,
          password_protected: editChannelForm.value.password?.trim()
            ? true
            : editChannelForm.value.remove_password
              ? false
              : editChannelForm.value.password_protected,
        };
      }
      // Optimistically apply locally so the action-sheet visibility
      // updates without waiting for a re-fetch. The server is
      // authoritative — a subsequent owner-config GET would refresh.
      const idx = channels.value.findIndex((c) => c.id === channel.id);
      if (idx >= 0) {
        channels.value[idx] = {
          ...channels.value[idx],
          name: editChannelForm.value.name.trim(),
          ...(description !== undefined ? { description } : {}),
          // Only stamp pinPermission locally when the user actually
          // chose a value in the dialog; otherwise the server-side
          // value (preserved by GET-then-SET) remains authoritative.
          ...(editChannelForm.value.pinPermission !== undefined
            ? { pinPermission: editChannelForm.value.pinPermission }
            : {}),
          ...(editChannelForm.value.newWaitingRoom ? { waitingRoom: editChannelForm.value.newWaitingRoom } : {}),
        };
      }
      return true;
    } catch (error) {
      if (generation === clientGeneration) actionError.value = normalizeError(error);
      return false;
    } finally {
      if (generation === clientGeneration) isSubmitting.value = false;
    }
  }

  /**
   * Read the open room's access settings from its owner form so the edit
   * dialog shows the current state. A room the user does not own refuses
   * the form; its access controls then stay hidden.
   */
  async function loadChannelAccessSettings(): Promise<void> {
    const generation = clientGeneration;
    const channel = currentChannel.value;
    const agent = xmppClient.value?.agent;
    channelAccessError.value = "";
    if (!channel?.jid || !agent) return;
    try {
      const access = await fetchMucRoomAccess(agent, channel.jid);
      if (generation !== clientGeneration || currentChannel.value?.id !== channel.id) return;
      const untouched = editChannelForm.value.description === (channel.description ?? "");
      channel.description = access.description;
      editChannelForm.value = {
        ...editChannelForm.value,
        ...(untouched ? { description: access.description ?? "" } : {}),
        waitingRoom: access.waitingRoom,
        newWaitingRoom: undefined,
      };
      if (access.isPublic === null) return;
      editChannelForm.value = {
        ...editChannelForm.value,
        is_public: access.isPublic,
        members_only: access.membersOnly ?? false,
        password_protected: access.passwordProtected ?? false,
        password: "",
        remove_password: false,
      };
    } catch (error) {
      if (generation !== clientGeneration || currentChannel.value?.id !== channel.id) return;
      // The owner form is the room owner's alone; anything else is a failed load.
      const refused = ["forbidden", "not-allowed"].includes(stanzaErrorContext(error).condition ?? "");
      channelAccessError.value = refused
        ? "Only the room's owner can change who can join."
        : "Couldn't load access settings. Close and reopen Room settings to try again.";
    }
  }

  const settingsReads = new Map<string, number>();

  /** Read what a listed room publishes about its settings again: the open room's, or `roomJid`'s. */
  async function refreshRoomSettings(roomJid = currentChannel.value?.jid): Promise<void> {
    const agent = xmppClient.value?.agent;
    if (!roomJid || !agent) return;
    const generation = clientGeneration;
    const key = bareJidKey(roomJid);
    const read = (settingsReads.get(key) ?? 0) + 1;
    settingsReads.set(key, read);
    const settings = await discoverRoomSettings(agent, roomJid);
    // A later change of the same room has its own read under way.
    if (!settings || generation !== clientGeneration || settingsReads.get(key) !== read) return;
    const { features, ...rest } = settings;
    for (const channel of channels.value) {
      if (!channel.jid || bareJidKey(channel.jid) !== key) continue;
      // Set in place: a new channel object would reset the settings form.
      // What a room on another server supports is learned when it is joined.
      Object.assign(channel, rest, features && !channel.remoteHost ? { features } : {});
    }
    for (const group of groupDms.value) {
      if (bareJidKey(group.roomJid) === key) group.pinPermission = settings.pinPermission;
    }
  }

  /** Destroy the selected room, then reload the structure so the selection moves off it. */
  async function deleteChannel(): Promise<boolean> {
    const generation = clientGeneration;
    const channel = currentChannel.value;
    const client = xmppClient.value;
    if (!channel?.jid || !client?.agent) {
      actionError.value = "XMPP session is not ready.";
      return false;
    }
    isSubmitting.value = true;
    clearActionError();
    try {
      client.assertRoomIdAvailable?.(channel.id);
      await destroyMucRoom(client.agent, channel.jid);
      if (generation !== clientGeneration) return false;
      channels.value = channels.value.filter((c) => c.id !== channel.id);
      await loadStructure();
      return generation === clientGeneration;
    } catch (error) {
      if (generation === clientGeneration) actionError.value = normalizeError(error);
      return false;
    } finally {
      if (generation === clientGeneration) isSubmitting.value = false;
    }
  }

  /**
   * Leave the current room on the home server, as Slack's "Leave channel":
   * the user's XEP-0402 bookmark records it (autojoin off, notifications
   * off) for every device, then the occupancy ends (XEP-0045 §7.14). The
   * room leaves the sidebar and stays in Browse rooms. Another room is
   * opened in its place. Returns `true` on success.
   */
  async function leaveChannel(store: Pick<NotifySettingsStore, "setMembership">): Promise<boolean> {
    const generation = clientGeneration;
    const channel = currentChannel.value;
    const client = xmppClient.value;
    if (!channel?.jid || channel.remoteHost || channel.isGroupDm || !client) return false;
    isSubmitting.value = true;
    clearActionError();
    try {
      const published = await store.setMembership(client, { roomJid: channel.jid, left: true, kind: roomConversationKind(channel.features), name: channel.name });
      if (generation !== clientGeneration) return false;
      // A server that stores no private data (XEP-0223) cannot keep the
      // bookmark, but the user still leaves: only the other devices are not
      // told.
      if (published !== "ok" && published !== "unsupported") {
        actionError.value = "Couldn't leave the room. Try again.";
        return false;
      }
      // The bookmark already keeps every device out; a room whose
      // occupancy already ended has nothing more to leave.
      await client.leaveRoom(channel.jid).catch(() => undefined);
      if (generation !== clientGeneration) return false;
      markChannelLeft(channel.id, true);
      if (published === "unsupported") {
        // The server still lists the room as joined, so reading its list back
        // would undo the leave; keep what this device did and say so.
        actionError.value = BOOKMARK_UNSUPPORTED_NOTE;
        return true;
      }
      await loadStructure();
      return generation === clientGeneration;
    } finally {
      if (generation === clientGeneration) isSubmitting.value = false;
    }
  }

  /**
   * Join a home room the user left again: the bookmark joins it on every
   * device from now on. The caller opens the room, which joins it here.
   */
  async function rejoinChannel(
    channelId: string,
    store: Pick<NotifySettingsStore, "setMembership">,
  ): Promise<boolean> {
    const generation = clientGeneration;
    const channel = channels.value.find((c) => c.id === channelId);
    const client = xmppClient.value;
    if (!channel?.jid || !client) return false;
    clearActionError();
    const published = await store.setMembership(client, { roomJid: channel.jid, left: false, kind: roomConversationKind(channel.features), name: channel.name });
    if (generation !== clientGeneration) return false;
    if (published !== "ok" && published !== "unsupported") {
      actionError.value = "Couldn't join the room. Try again.";
      return false;
    }
    markChannelLeft(channelId, false);
    if (published === "unsupported") actionError.value = BOOKMARK_UNSUPPORTED_NOTE;
    return true;
  }

  /**
   * Move a channel to a different XEP-0503 Space. Returns `true` on
   * success.
   *
   * Implementation publishes the channel's `<conference>` bookmark
   * to the target Space; the server (per XEP-0503 single-membership
   * enforcement) retracts the item from every other Space before
   * persisting, so no separate retract is required here.
   *
   * Re-loads the channel structure after a successful move so the
   * sidebar groups reflect the new membership.
   */
  async function moveChannelToSpace(
    channelId: string,
    targetSpaceId: string,
  ): Promise<boolean> {
    const generation = clientGeneration;
    const channel = channels.value.find((c) => c.id === channelId);
    if (!channel?.jid) {
      actionError.value = "This room can't be moved: its address is unknown.";
      return false;
    }
    if (channel.spaceId === targetSpaceId) {
      // No-op: already in the target Space. Surface as success so
      // the UI clears its pending state.
      return true;
    }
    const client = xmppClient.value;
    const sess = session.value;
    if (!client?.agent || !sess) {
      actionError.value = "XMPP session is not ready.";
      return false;
    }
    const spacesService = spacesServiceJid.value ?? spacesServiceDomain(sess.jid);
    isSubmitting.value = true;
    try {
      client.assertRoomIdAvailable?.(channelId);
      await moveMucToSpace(client.agent, spacesService, targetSpaceId, channel.jid, {
        name: channel.name,
        autojoin: true,
      });
      if (generation !== clientGeneration) return false;
      // Optimistically update local state so the channel re-groups
      // in the sidebar before the next structure reload.
      const idx = channels.value.findIndex((c) => c.id === channelId);
      if (idx >= 0) {
        channels.value[idx] = { ...channels.value[idx], spaceId: targetSpaceId };
      }
      await loadStructure(channelId);
      return generation === clientGeneration;
    } catch (error) {
      if (generation === clientGeneration) actionError.value = normalizeError(error);
      return false;
    } finally {
      if (generation === clientGeneration) isSubmitting.value = false;
    }
  }

  /**
   * Link the room `roomJid` on another server into the Space `spaceId`, or
   * (with `name` null) take it out. Returns why it failed, or null.
   */
  async function setSpaceLink(spaceId: string, roomJid: string, name: string | null): Promise<string | null> {
    const generation = clientGeneration;
    const agent = xmppClient.value?.agent;
    const sess = session.value;
    if (!agent || !sess) return "You're not connected right now.";
    const spacesService = spacesServiceJid.value ?? spacesServiceDomain(sess.jid);
    try {
      if (name === null) await retractSpaceLink(agent, spacesService, spaceId, roomJid);
      else await publishSpaceLink(agent, spacesService, spaceId, roomJid, name);
      if (generation === clientGeneration) await loadStructure();
      return null;
    } catch (error) {
      return spaceLinkError(error);
    }
  }

  function clearData() {
    clientGeneration++;
    selectionRequestId++;
    spaceRequestId++;
    structureRequestId++;
    memberRequestId++;
    waddles.value = [];
    channels.value = [];
    groupDms.value = [];
    members.value = [];
    memberLoadState.value = "idle";
    memberSnapshotsByChannelId.clear();
    botRequestId++;
    botsByChannelId.value = {};
    serverRole.value = null;
    mucServiceJid.value = null;
    spacesServiceJid.value = null;
    homeMucService.value = null;
    homeComponents.value = null;
    federationAvailable.value = false;
    meetingVisitorsAllowed.value = false;
    remoteRoomSuggestions.value = [];
    unavailableRemoteRooms.value = [];
    activeChannelId.value = null;
    selectedSpaceId.value = null;
    hasLoadedStructure.value = false;
    isLoadingStructure.value = false;
    isSubmitting.value = false;
    actionError.value = "";
    editWaddleForm.value = { name: "", description: "", is_public: true };
    settingsSpaceId.value = null;
    editChannelForm.value = { name: "", description: "", position: 0 };
    resetForms();
  }

  return {
    waddles,
    channels,
    groupDms,
    members,
    roomBots,
    memberLoadState,
    serverRole,
    mucServiceJid,
    spacesServiceJid,
    homeMucService,
    homeComponents,
    federationAvailable,
    meetingVisitorsAllowed,
    remoteRoomSuggestions,
    unavailableRemoteRooms,
    activeSpaceId,
    activeChannelId,
    isLoadingStructure,
    hasLoadedStructure,
    isSubmitting,
    editWaddleForm,
    settingsSpaceId,
    settingsSpace,
    createChannelForm,
    editChannelForm,
    loadChannelAccessSettings,
    refreshRoomSettings,
    channelAccessError,
    currentSpace,
    isEmptyDeployment,
    currentChannel,
    currentRole,
    sortedSpaces,
    sortedChannels,
    leftChannels,
    leaveChannel,
    rejoinChannel,
    canLeaveCurrentChannel,
    sortedMembers,
    canManageCommunity,
    canManageChannels,
    canManageChannelsIn,
    canCreateSpaces,
    creatableSpaces,
    homeHostsRooms,
    canManageCurrentChannel,
    canDeleteCurrentChannel,
    canOpenRoomSettings,
    currentChannelIsRemote,
    canManageMembers,
    canManageCurrentMembers,
    loadSpace,
    loadStructure,
    reloadChannelMembers,
    reloadRoomBotsIfUnlisted,
    reloadFocusedRoomBots,
    prepareCreateChannelForContext,
    updateWaddle,
    setSpaceImage,
    deleteWaddle,
    createChannel,
    updateChannel,
    deleteChannel,
    moveChannelToSpace,
    setSpaceLink,
    clearData,
    resetForms,
  };
}

/** What a refused link means to whoever tried it. */
function spaceLinkError(error: unknown): string {
  switch (stanzaErrorContext(error).condition) {
    case "not-acceptable":
      return "This server can't link that room. Only rooms on servers it reaches can be linked, and a space holds up to 100 of them.";
    case "bad-request":
      return "That isn't a room address.";
    case "forbidden":
      return "Only the space's admins can change its rooms.";
    case "item-not-found":
      return "The space no longer lists that room.";
    default:
      return "The space couldn't be changed. Try again.";
  }
}
