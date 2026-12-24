import { atom } from "nanostores";
import { toast } from "@/ui/toaster";
import { stanzaErrorContext, stanzaErrorText } from "@/lib/xmpp/stanza-error-context";
import { bareJidKey, barePeerJid, fullJidIdentityKey } from "@/lib/xmpp/jid";
import { parseExtensionCommandForm } from "@/lib/xmpp/extension-commands/form-fields";
import { requireRawIq } from "@/lib/xmpp/extension-commands/transport";
import type { XmppSendIq } from "@/lib/xmpp/extension-commands/types";
import { buildCommandIqXml, parseCommandIqResult } from "@/lib/xmpp/extension-commands/xml";
import { $callState } from "./call-store";

export const REMOVE_COMMAND_NODE = "urn:waddle:call:remove:0";
export const $removeOffered = atom(false);
let offerGeneration = 0;

// A fresh connection may offer removal again for the same room and SID.
export function withdrawRemovalOffer() {
  offerGeneration++;
  $removeOffered.set(false);
}

/** The server supplies opaque choices scoped to this room and command session. */
export async function beginRemoval(xmpp: XmppSendIq) {
  const call = $callState.get();
  if (!$removeOffered.get() || call.phase !== "active" || call.kind !== "muc") {
    throw new Error("Removal unavailable");
  }
  const { sid, peer } = call;
  const room = barePeerJid(peer);
  const send = requireRawIq(xmpp);
  const generation = offerGeneration;
  const identity = fullJidIdentityKey(call.join.identity);
  const current = () => {
    const state = $callState.get();
    return generation === offerGeneration && $removeOffered.get()
      && state.phase === "active" && state.kind === "muc"
      && state.sid === sid && bareJidKey(state.peer) === bareJidKey(room)
      && fullJidIdentityKey(state.join.identity) === identity;
  };
  let response: ReturnType<typeof parseCommandIqResult>;
  try {
    response = parseCommandIqResult(await send(buildCommandIqXml(room, REMOVE_COMMAND_NODE, "execute")));
  } catch (error) {
    if (!current()) return { kind: "stale" as const };
    throw error;
  }
  if (!current()) return { kind: "stale" as const };
  if (response.status === "completed" && response.notes[0]?.type === "info") {
    return { kind: "empty" as const, message: response.notes[0].value };
  }
  const { sessionId } = response;
  if (!sessionId || response.status !== "executing") throw new Error("Missing removal form");
  let ended = false;
  let submitting = false;
  async function cancel() {
    if (ended || submitting || generation !== offerGeneration) return;
    ended = true;
    await send(buildCommandIqXml(room, REMOVE_COMMAND_NODE, "cancel", undefined, sessionId));
  }
  const form = parseExtensionCommandForm(response.form);
  const type = form.find(f => f.name === "FORM_TYPE" && f.hidden);
  const options = form.find(f => f.name === "participant" && f.type === "list-single")?.options.filter(o => o.value);
  if (type?.value !== REMOVE_COMMAND_NODE || !options?.length
    || !response.actions?.allowed.includes("complete")) {
    await cancel();
    throw new Error("No eligible participants");
  }
  return {
    kind: "selection" as const,
    options,
    current,
    cancel,
    async complete(value: string) {
      if (ended || submitting || !current() || !options.some(option => option.value === value)) {
        throw new Error("Invalid participant selection");
      }
      submitting = true;
      try {
        const fields = [{ name: "FORM_TYPE", value: REMOVE_COMMAND_NODE }, { name: "participant", value }];
        const result = parseCommandIqResult(await send(buildCommandIqXml(room, REMOVE_COMMAND_NODE, "complete", fields, sessionId)));
        ended = result.status === "completed" || result.status === "canceled";
        if (result.status !== "completed" || result.notes.some(note => note.type === "error")) {
          throw new Error("Removal refused");
        }
        return result.notes[0];
      } finally {
        submitting = false;
      }
    },
  };
}

export type RemovalSelection = Extract<Awaited<ReturnType<typeof beginRemoval>>, { kind: "selection" }>;

/** A late reply must never explain a different account or call. */
export async function runRoomCallRemoval(selection: RemovalSelection, value: string, attached: () => boolean) {
  try {
    const note = await selection.complete(value);
    if (!attached() || !selection.current()) return;
    toast({ title: note?.value || "Participant removed from this call.", tone: note?.type === "warn" ? "warning" : "neutral" });
  } catch (error) {
    // A rejected IQ may leave a correctable XEP-0050 session on the server.
    void selection.cancel().catch(() => { /* Abandoned sessions expire. */ });
    if (!attached() || !selection.current()) return;
    const condition = stanzaErrorContext(error).condition;
    const title = condition === "forbidden" ? stanzaErrorText(error) ?? "Only a moderator can remove someone from this call."
      : condition === "item-not-found" ? "The call or participant is no longer available."
      : "Could not confirm removal. Check the participant list before trying again.";
    toast({ title, tone: "danger" });
  }
}
