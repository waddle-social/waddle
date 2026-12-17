import { ARCHIVED_ROOM_REASON } from "@/lib/xmpp/meeting-room";

interface ComposerPlaceholderInput {
  slowModeCooldown: number;
  needsForumTitle: boolean;
  isForumChannel: boolean;
  /** Surface-specific override, e.g. `Message bob` in a DM or `Reply…` in a thread. */
  placeholder?: string;
  channelName: string;
  /** The user has no voice here (XEP-0045 §7.5: a visitor in a moderated room). */
  noVoice?: boolean;
  /** The room is archived: nobody can post here. */
  archived?: boolean;
}

/** The composer's empty-editor hint; transient states outrank the surface's own wording. */
export function composerPlaceholder(input: ComposerPlaceholderInput): string {
  if (input.archived) return ARCHIVED_ROOM_REASON;
  if (input.noVoice) return "Only moderators can post in this room";
  if (input.slowModeCooldown > 0) return `Slow mode — wait ${input.slowModeCooldown}s`;
  if (input.needsForumTitle) return "Write the opening post";
  if (input.isForumChannel) return "Reply in this topic";
  return input.placeholder ?? `Message #${input.channelName}`;
}
