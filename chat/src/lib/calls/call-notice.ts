import { toast } from "@/ui/toaster";
import { bareJidKey, resourceOf } from "@/lib/xmpp/jid";
import type { WasmCallNotice } from "@/lib/xmpp/wasm-types";
import { normalizeMucCallRoomJid } from "./muc-call-presence";
import type { CallState } from "./types";

export const MUTED_BY_MODERATOR_CODE = "muted-by-moderator";

const MUTED_BY_MODERATOR_TOAST_ID = "call-muted-by-moderator";
const MUTED_BY_MODERATOR_TOAST_DURATION_MS = 5_000;

export function handleMutedByModeratorNotice(input: {
  notice: WasmCallNotice;
  from: string;
  to?: string;
  callState: CallState;
  selfFullJid: string;
}): void {
  const { callState, from, to, selfFullJid } = input;
  if (callState.phase !== "active" || callState.kind !== "muc") return;
  if (!from || from.includes("/")) return;
  if (normalizeMucCallRoomJid(from) !== normalizeMucCallRoomJid(callState.peer)) {
    return;
  }
  const expectedResource = resourceOf(selfFullJid);
  const toResource = to ? resourceOf(to) : "";
  if (!expectedResource || !toResource || toResource !== expectedResource) {
    return;
  }
  if (to && bareJidKey(to) !== bareJidKey(selfFullJid)) {
    return;
  }
  const actor = input.notice.values
    .find((entry) => entry.name === "actor")
    ?.value.trim();
  const title = actor
    ? `${actor} muted your microphone. Unmute when you're ready.`
    : "A moderator muted your microphone. Unmute when you're ready.";
  toast({
    id: MUTED_BY_MODERATOR_TOAST_ID,
    title,
    tone: "neutral",
    duration: MUTED_BY_MODERATOR_TOAST_DURATION_MS,
  });
}
