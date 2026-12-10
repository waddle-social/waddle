import { shouldShowChannelForegroundNotification } from "@/shell/notifications";
import { barePeerJid, type LiveDmMessage, type RoomActivityEvent } from "@/lib/xmpp-client";
import type { ConversationKind, NotifySettingsStore } from "@/lib/notify-settings";
import { mentionMatchesBareJid } from "@/lib/mentions";
import { attachmentPreviewLabel } from "@/lib/message-media";
import { addressLabel, displayNameFor, personLabel } from "@/lib/display-names";

export interface ChannelActivityNotificationDeps {
  notifySettings: Pick<NotifySettingsStore, "getMode">;
  notifications: {
    showMentionNotification: (opts: {
      senderNick: string;
      channelName: string;
      body: string;
      roomJid: string;
      isBroadcast: boolean;
      stanzaId?: string;
      accountJid?: string | null;
      threadId?: string;
      onNavigate?: (roomJid: string, threadId?: string) => void;
    }) => void;
    showChannelMessageNotification: (opts: {
      senderNick: string;
      channelName: string;
      body: string;
      roomJid: string;
      stanzaId?: string;
      accountJid?: string | null;
      threadId?: string;
      onNavigate?: (roomJid: string, threadId?: string) => void;
    }) => void;
  };
  messageSound?: {
    play: (key: string) => void | Promise<void>;
  };
  messageSoundsEnabled?: () => boolean;
  canShowForegroundNotification?: () => boolean;
  isDoNotDisturb?: () => boolean;
  isTabFocused?: () => boolean;
  sessionJid: string | null | undefined;
  resolveChannelNameFromJid: (roomJid: string) => string | null;
  /** The room's XEP-0492 §3 group kind, which picks its default mode. */
  resolveChannelKindFromJid: (roomJid: string) => ConversationKind;
  onNavigate: (roomJid: string, threadId?: string) => void;
}

export interface DmActivityNotificationDeps {
  notifySettings: Pick<NotifySettingsStore, "getMode">;
  notifications: {
    showDmNotification: (opts: {
      senderUsername: string;
      peerJid: string;
      body: string;
      stanzaId?: string;
      accountJid?: string | null;
      threadId?: string;
      onNavigate?: (peerJid: string, threadId?: string) => void;
    }) => void;
  };
  messageSound?: {
    play: (key: string) => void | Promise<void>;
  };
  messageSoundsEnabled?: () => boolean;
  canShowForegroundNotification?: () => boolean;
  isDoNotDisturb?: () => boolean;
  isTabFocused?: () => boolean;
  sessionJid: string | null | undefined;
  activePeerJid: string | null | undefined;
  onNavigate: (peerJid: string, threadId?: string) => void;
}

/** The sender of a room message by display name: the stamp, else the occupant's known name, else the nick. */
function roomActivitySenderLabel(event: RoomActivityEvent): string {
  if (event.authorRealJid) return displayNameFor(event.authorRealJid) ?? event.senderName ?? event.nick;
  return event.senderName ?? addressLabel(`${barePeerJid(event.roomJid)}/${event.nick}`);
}

export function showForegroundNotificationForChannelActivity(
  event: RoomActivityEvent,
  deps: ChannelActivityNotificationDeps,
): void {
  // Our own message, sent from another device, never alerts us.
  if (event.authorRealJid && barePeerJid(event.authorRealJid) === barePeerJid(deps.sessionJid ?? "")) return;
  const channelName = deps.resolveChannelNameFromJid(event.roomJid) ?? "unknown";
  const isBroadcast = !!event.broadcastMention;
  const isPersonalMention = event.mentions?.some((mention) =>
    mentionMatchesBareJid(mention, deps.sessionJid)
  ) ?? false;
  const isMention = isBroadcast || isPersonalMention;
  const mode = deps.notifySettings.getMode(event.roomJid, deps.resolveChannelKindFromJid(event.roomJid));

  if (!shouldShowChannelForegroundNotification({ mode, isMention })) return;
  if (deps.isDoNotDisturb?.() === true) return;
  if (deps.canShowForegroundNotification?.() === false) return;

  if (deps.isTabFocused?.() === false && deps.messageSoundsEnabled?.() !== false) {
    void deps.messageSound?.play(messageSoundKey(event.roomJid, event.stanzaId));
  }

  const senderNick = roomActivitySenderLabel(event);
  const banner = {
    accountJid: deps.sessionJid,
    ...(event.threadId ? { threadId: event.threadId } : {}),
  };
  if (isMention) {
    deps.notifications.showMentionNotification({
      senderNick,
      channelName,
      body: event.body,
      roomJid: event.roomJid,
      isBroadcast,
      stanzaId: event.stanzaId,
      ...banner,
      onNavigate: deps.onNavigate,
    });
    return;
  }

  deps.notifications.showChannelMessageNotification({
    senderNick,
    channelName,
    body: event.body,
    roomJid: event.roomJid,
    stanzaId: event.stanzaId,
      ...banner,
    onNavigate: deps.onNavigate,
  });
}

export function showForegroundNotificationsForChannelActivities(
  events: RoomActivityEvent[],
  deps: ChannelActivityNotificationDeps,
): void {
  for (const event of events) {
    showForegroundNotificationForChannelActivity(event, deps);
  }
}

export function showForegroundNotificationForDmActivity(
  message: LiveDmMessage,
  deps: DmActivityNotificationDeps,
): void {
  const isSelf = barePeerJid(message.fromJid) === barePeerJid(deps.sessionJid ?? "");
  // An open conversation in a tab nobody is looking at is not being read.
  const isViewingThisDm = deps.activePeerJid === message.peerJid && deps.isTabFocused?.() !== false;
  if (isSelf || isViewingThisDm) return;

  const mode = deps.notifySettings.getMode(message.peerJid, "direct-chat");
  const isMention = message.mentions?.some((mention) =>
    mentionMatchesBareJid(mention, deps.sessionJid)
  ) ?? false;
  if (!shouldShowChannelForegroundNotification({ mode, isMention })) return;
  if (deps.isDoNotDisturb?.() === true) return;
  if (deps.canShowForegroundNotification?.() === false) return;

  if (deps.isTabFocused?.() === false && deps.messageSoundsEnabled?.() !== false) {
    void deps.messageSound?.play(messageSoundKey(message.peerJid, message.stanzaId ?? message.id));
  }

  deps.notifications.showDmNotification({
    // A MUC private message's sender is an occupant: keep its nick.
    senderUsername: message.mucPm
      ? message.nick
      : displayNameFor(message.fromJid) ?? message.senderDisplayName ?? personLabel(message.fromJid, message.nick),
    peerJid: message.peerJid,
    body: message.body || attachmentPreviewLabel(message.sharedFiles),
    stanzaId: message.stanzaId,
    accountJid: deps.sessionJid,
    // A thread's root message carries its own id as the thread id.
    ...(message.threadId && message.threadId !== message.id ? { threadId: message.threadId } : {}),
    onNavigate: deps.onNavigate,
  });
}

function messageSoundKey(conversationJid: string, stanzaId: string | undefined): string {
  return `message:${conversationJid}:${stanzaId ?? createUnstampedMessageSoundId()}`;
}

function createUnstampedMessageSoundId(): string {
  if (typeof crypto !== "undefined" && typeof crypto.randomUUID === "function") {
    return `unstamped-${crypto.randomUUID()}`;
  }
  return `unstamped-${Date.now()}-${Math.random().toString(36).slice(2)}`;
}
