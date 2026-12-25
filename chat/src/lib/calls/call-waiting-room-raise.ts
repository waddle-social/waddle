import { atom } from "nanostores";
import { toast } from "@/ui/toaster";
import { WAITING_ROOM_LEVELS, type WaitingRoomLevel } from "@/lib/waiting-room-level";
import { stanzaErrorContext, stanzaErrorText } from "@/lib/xmpp/stanza-error-context";
import { parseExtensionCommandForm } from "@/lib/xmpp/extension-commands/form-fields";
import { requireRawIq } from "@/lib/xmpp/extension-commands/transport";
import type { XmppSendIq } from "@/lib/xmpp/extension-commands/types";
import { buildCommandIqXml, parseCommandIqResult } from "@/lib/xmpp/extension-commands/xml";
import { isSameActiveMucCall } from "./call-store";

/**
 * A moderator raises who waits, for one live call
 * (`server/docs/specs/waiting-room-level.md`). The raise ends with the call,
 * and nothing takes it back.
 */
export const RAISE_COMMAND_NODE = "urn:waddle:call:waiting-room:0";

interface RaiseOffer {
  room: string;
  sid: string;
  identity: string;
}
/** Set while the active call's room offers us the command. */
export const $raiseOffer = atom<RaiseOffer | null>(null);

export interface Raise {
  /** The levels above the one in force, as the room offers them. */
  levels: typeof WAITING_ROOM_LEVELS;
  /** Whether this is still about the call on screen. */
  current: () => boolean;
  complete: (level: WaitingRoomLevel) => Promise<void>;
  cancel: () => void;
}

/** Ask the room for the levels. `null` when there is nothing to choose from any more. */
export async function beginRaise(xmpp: XmppSendIq): Promise<Raise | null> {
  const offer = $raiseOffer.get();
  if (!offer) return null;
  const { room, sid, identity } = offer;
  const current = () => $raiseOffer.get() === offer && isSameActiveMucCall(room, sid, identity);
  let ended = false;
  try {
    const send = requireRawIq(xmpp);
    const response = parseCommandIqResult(await send(buildCommandIqXml(room, RAISE_COMMAND_NODE, "execute")));
    const { sessionId } = response;
    if (!sessionId || response.status !== "executing") throw new Error("Missing waiting-room form");
    const cancel = () => {
      if (ended) return;
      ended = true;
      void send(buildCommandIqXml(room, RAISE_COMMAND_NODE, "cancel", undefined, sessionId)).catch(() => {
        // The server expires abandoned sessions.
      });
    };
    const form = parseExtensionCommandForm(response.form);
    const call = form.find(({ name }) => name === "call")?.value;
    const offered = form.find(({ name }) => name === "level")?.options ?? [];
    const levels = WAITING_ROOM_LEVELS.filter((level) => offered.some(({ value }) => value === level.value));
    if (!current() || !call || levels.length === 0) {
      cancel();
      if (!current()) return null;
      throw new Error("No level to raise to");
    }
    return {
      levels,
      current,
      cancel,
      async complete(level) {
        const result = parseCommandIqResult(await send(buildCommandIqXml(room, RAISE_COMMAND_NODE, "complete", [
          { name: "FORM_TYPE", value: RAISE_COMMAND_NODE },
          { name: "call", value: call },
          { name: "level", value: level },
        ], sessionId)));
        if (result.status !== "completed" || result.notes.some(({ type }) => type === "error")) {
          throw new Error("Raise refused");
        }
        ended = true;
      },
    };
  } catch (error) {
    if (current()) {
      const gone = stanzaErrorContext(error).condition === "item-not-found";
      toast(gone
        ? { title: "The waiting room can’t be raised for this huddle any more." }
        : { title: "We couldn’t load the waiting room’s levels. Try again.", tone: "warning" });
    }
    return null;
  }
}

function refusalText(error: unknown): string {
  switch (stanzaErrorContext(error).condition) {
    case "forbidden": return stanzaErrorText(error) ?? "Only a moderator can raise the waiting room.";
    case "not-acceptable": return "Another moderator has raised it higher already.";
    case "item-not-found": return "That huddle has ended.";
    default: return "We couldn’t confirm the change. Try again.";
  }
}

/** Raise the call to `level` and say how it went, unless another call is on screen by then. */
export async function submitRaise(raise: Raise, level: WaitingRoomLevel): Promise<void> {
  const chosen = raise.levels.find(({ value }) => value === level);
  if (!chosen || !raise.current()) return;
  try {
    await raise.complete(level);
    if (raise.current()) toast({ title: `Waiting room raised to ${chosen.label} for this huddle.` });
  } catch (error) {
    // A refused submission may leave the session open on the server.
    raise.cancel();
    if (raise.current()) toast({ title: refusalText(error), tone: "danger" });
  }
}
