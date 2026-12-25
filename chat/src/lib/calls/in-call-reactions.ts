import { atom } from "nanostores";
import { bareJidKey, fullJidIdentityKey } from "@/lib/xmpp/jid";
import type { CallState } from "./types";

const IN_CALL_REACTION_TTL_MS = 2_400;
const MAX_IN_CALL_REACTIONS = 8;

export type InCallReactionAnimation = {
  id: string;
  sid: string;
  emoji: string;
  from: string;
  createdAt: number;
  expiresAt: number;
};

export type InCallReactionAction =
  | {
      kind: "received";
      sid: string;
      emoji: string;
      from: string;
      now: number;
    }
  | { kind: "expire"; now: number }
  | { kind: "clear" };

export const $inCallReactions = atom<InCallReactionAnimation[]>([]);

let sequence = 0;

export function reduceInCallReactions(
  current: readonly InCallReactionAnimation[],
  action: InCallReactionAction,
): InCallReactionAnimation[] {
  switch (action.kind) {
    case "received": {
      const active = current.filter((reaction) => reaction.expiresAt > action.now);
      const next: InCallReactionAnimation = {
        id: `${action.sid}:${action.now}:${sequence++}`,
        sid: action.sid,
        emoji: action.emoji,
        from: action.from,
        createdAt: action.now,
        expiresAt: action.now + IN_CALL_REACTION_TTL_MS,
      };
      return [...active, next].slice(-MAX_IN_CALL_REACTIONS);
    }
    case "expire":
      return current.filter((reaction) => reaction.expiresAt > action.now);
    case "clear":
      return [];
  }
}

const graphemes = new Intl.Segmenter();
/** The longest emoji has about ten scalars; one "character" can have hundreds. */
const LONGEST_EMOJI = 12;

function isOneEmoji(text: string): boolean {
  // A digit, "#" or "✌" is an emoji only with the emoji selector or a skin tone.
  return /^(?:\p{Emoji_Presentation}|\p{Emoji}[\uFE0F\p{Emoji_Modifier}])/u.test(text)
    && [...text].length <= LONGEST_EMOJI
    && [...graphemes.segment(text)].length === 1;
}

/**
 * Show a reaction that arrived, if it is for the active call. A 1:1 call
 * shares one sid with its peer's device. In a room's call each device makes
 * its own sid, so there the room it came through says which call it is for.
 */
export function acceptInCallReaction(
  callState: CallState,
  reaction: { sid: string; emoji: string; from: string; isGroupchat: boolean },
): void {
  const { sid, emoji, from, isGroupchat } = reaction;
  if (callState.phase !== "active" || !isOneEmoji(emoji)) return;
  const belongs = callState.kind === "muc"
    ? isGroupchat && from.includes("/") && bareJidKey(from) === bareJidKey(callState.peer)
    : !isGroupchat && sid === callState.sid && fullJidIdentityKey(from) === fullJidIdentityKey(callState.peer);
  if (belongs) receiveInCallReaction({ sid: callState.sid, emoji, from });
}

export function activeInCallReactions(
  callState: CallState,
  reactions: readonly InCallReactionAnimation[],
): InCallReactionAnimation[] {
  if (callState.phase !== "active") return [];
  return reactions.filter((reaction) => reaction.sid === callState.sid);
}

export function hashInCallReactionId(value: string): number {
  let hash = 0;
  for (let index = 0; index < value.length; index += 1) {
    hash = (hash * 31 + value.charCodeAt(index)) | 0;
  }
  return hash;
}

export function receiveInCallReaction(input: {
  sid: string;
  emoji: string;
  from: string;
  now?: number;
}): void {
  const now = input.now ?? Date.now();
  $inCallReactions.set(
    reduceInCallReactions($inCallReactions.get(), {
      kind: "received",
      sid: input.sid,
      emoji: input.emoji,
      from: input.from,
      now,
    }),
  );
}

export function expireInCallReactions(now = Date.now()): void {
  $inCallReactions.set(
    reduceInCallReactions($inCallReactions.get(), {
      kind: "expire",
      now,
    }),
  );
}

export function clearInCallReactions(): void {
  $inCallReactions.set([]);
}
