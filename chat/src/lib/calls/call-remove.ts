import { atom } from "nanostores";
import { barePeerJid } from "@/lib/xmpp/jid";
import { parseExtensionCommandForm } from "@/lib/xmpp/extension-commands/form-fields";
import { requireRawIq } from "@/lib/xmpp/extension-commands/transport";
import type { XmppSendIq } from "@/lib/xmpp/extension-commands/types";
import { buildCommandIqXml, parseCommandIqResponse } from "@/lib/xmpp/extension-commands/xml";
import { $callState } from "./call-store";

export const REMOVE_COMMAND_NODE = "urn:waddle:call:remove:0";
export const $removeOffered = atom(false);

/** The server supplies opaque choices scoped to this room and command session. */
export async function beginRemoval(xmpp: XmppSendIq) {
  const call = $callState.get();
  if (!$removeOffered.get() || call.phase !== "active" || call.kind !== "muc") {
    throw new Error("Removal unavailable");
  }
  const { sid, peer } = call;
  const room = barePeerJid(peer);
  const send = requireRawIq(xmpp);
  const response = parseCommandIqResponse(await send(buildCommandIqXml(room, REMOVE_COMMAND_NODE, "execute")));
  if (response.status === "completed" && response.notes[0]?.type === "info") {
    return { kind: "empty" as const, message: response.notes[0].value };
  }
  const { sessionId } = response;
  if (!sessionId || response.status !== "executing") throw new Error("Missing removal form");
  const current = () => {
    const state = $callState.get();
    return $removeOffered.get() && state.phase === "active" && state.kind === "muc"
      && state.sid === sid && state.peer === peer;
  };
  let ended = false;
  async function cancel() {
    if (ended) return;
    ended = true;
    await send(buildCommandIqXml(room, REMOVE_COMMAND_NODE, "cancel", undefined, sessionId));
  }
  const form = parseExtensionCommandForm(response.form);
  const type = form.find(f => f.name === "FORM_TYPE" && f.hidden);
  const options = form.find(f => f.name === "participant" && f.type === "list-single")?.options.filter(o => o.value);
  if (type?.value !== REMOVE_COMMAND_NODE || !options?.length
    || !current() || !response.actions?.allowed.includes("complete")) {
    await cancel();
    throw new Error("No eligible participants");
  }
  return {
    kind: "selection" as const,
    options,
    cancel,
    async complete(value: string) {
      if (ended || !current() || !options.some(option => option.value === value)) {
        throw new Error("Invalid participant selection");
      }
      ended = true;
      const fields = [{ name: "FORM_TYPE", value: REMOVE_COMMAND_NODE }, { name: "participant", value }];
      const result = parseCommandIqResponse(await send(buildCommandIqXml(room, REMOVE_COMMAND_NODE, "complete", fields, sessionId)));
      if (result.status !== "completed" || result.notes.some(note => note.type === "error")) {
        throw new Error("Removal refused");
      }
      return result.notes[0];
    },
  };
}
