import { atom, map } from "nanostores";
import { toast } from "@/ui/toaster";
import { bareJidKey, barePeerJid, resourceOf } from "@/lib/xmpp/jid";
import type { MucRole } from "@/lib/xmpp/types";
import type { WasmCallNotice } from "@/lib/xmpp/wasm-types";
import { NS_ADHOC_COMMANDS } from "@/lib/xmpp/extension-commands/constants";
import { requireRawIq } from "@/lib/xmpp/extension-commands/transport";
import type { XmppSendIq } from "@/lib/xmpp/extension-commands/types";
import {
  buildCommandIqXml,
  escapeXml,
  parseCommandIqResponse,
  readXmlAttr,
} from "@/lib/xmpp/extension-commands/xml";
import { $callState } from "./call-store";
import { normalizeMucCallRoomJid } from "./muc-call-presence";
import type { CallState } from "./types";

export const MUTE_ALL_COMMAND_NODE = "urn:waddle:call:mute-all:0";
const NS_DISCO_ITEMS = "http://jabber.org/protocol/disco#items";
const MUTE_ALL_TOAST_ID = "call-mute-all-result";
const MUTED_BY_MODERATOR_TOAST_ID = "call-muted-by-moderator";
const MUTED_BY_MODERATOR_CODE = "muted-by-moderator";
const MUTE_ALL_TOAST_DURATION_MS = 5_000;

type MuteAllNoteType = "info" | "warn" | "error";

export interface MuteAllResult {
  status: string;
  noteType: MuteAllNoteType;
  message: string;
}

/** True while the active room call's room advertises `urn:waddle:call:mute-all:0` to us. */
export const $muteAllOffered = atom<boolean>(false);

/** True while a mute-all command IQ is in flight. */
export const $muteAllPending = atom<boolean>(false);

/**
 * Our own live MUC role per normalized room JID, fed by self-presence stanzas.
 * Watching this lets the call host re-run room command discovery as soon as
 * our moderator role is granted or revoked mid-call.
 */
export const $ownRoomRoleByRoom = map<Record<string, MucRole>>({});

let availabilityGen = 0;

export function applyOwnRoomRolePresence(roomJid: string, role: MucRole | null): void {
  const room = normalizeMucCallRoomJid(roomJid);
  if (!room) return;
  const current = $ownRoomRoleByRoom.get();
  if (!role || role === "none") {
    if (!(room in current)) return;
    const next = { ...current };
    delete next[room];
    $ownRoomRoleByRoom.set(next);
    return;
  }
  if (current[room] === role) return;
  $ownRoomRoleByRoom.set({ ...current, [room]: role });
}

function clearOwnRoomRoles(): void {
  if (Object.keys($ownRoomRoleByRoom.get()).length === 0) return;
  $ownRoomRoleByRoom.set({});
}

export function resetMuteAllState(): void {
  availabilityGen += 1;
  $muteAllOffered.set(false);
  $muteAllPending.set(false);
  clearOwnRoomRoles();
}

export async function discoverRoomCallMuteAll(
  xmpp: XmppSendIq,
  roomJid: string,
): Promise<boolean> {
  const bareRoom = barePeerJid(roomJid).trim();
  if (!bareRoom) return false;
  try {
    if (typeof xmpp.getDiscoItems === "function") {
      const result = await xmpp.getDiscoItems(bareRoom, NS_ADHOC_COMMANDS);
      return (result.items ?? []).some((item) => item.node === MUTE_ALL_COMMAND_NODE);
    }
    if (typeof xmpp.send_raw_iq !== "function") return false;
    const xml = `<iq type="get" id="${crypto.randomUUID()}" to="${escapeXml(bareRoom)}"><query xmlns="${NS_DISCO_ITEMS}" node="${NS_ADHOC_COMMANDS}"/></iq>`;
    const responseXml = await xmpp.send_raw_iq(xml);
    for (const [, attrs] of responseXml.matchAll(/<item\b([^>]*)\/?>(?:<\/item>)?/g)) {
      if (readXmlAttr(attrs, "node") === MUTE_ALL_COMMAND_NODE) {
        return true;
      }
    }
    return false;
  } catch {
    return false;
  }
}

function normalizeNoteType(type?: string): MuteAllNoteType {
  if (type === "warn" || type === "error" || type === "info") return type;
  return "info";
}

export async function executeRoomCallMuteAll(
  xmpp: XmppSendIq,
  roomJid: string,
): Promise<MuteAllResult> {
  const bareRoom = barePeerJid(roomJid).trim();
  if (!bareRoom) {
    throw new Error("Cannot mute all without a room address.");
  }
  const sendRawIq = requireRawIq(xmpp);
  const iqXml = buildCommandIqXml(bareRoom, MUTE_ALL_COMMAND_NODE, "execute");
  const responseXml = await sendRawIq(iqXml);
  const parsed = parseCommandIqResponse(responseXml);
  const note = parsed.notes[0];
  const noteType = normalizeNoteType(note?.type);
  const message = note?.value || (parsed.status === "completed" ? "Muted all participants." : "Could not mute all participants.");
  return {
    status: parsed.status ?? "completed",
    noteType,
    message,
  };
}

export async function refreshMuteAllAvailability(
  xmpp: XmppSendIq | null,
  callState: CallState,
): Promise<boolean> {
  const gen = ++availabilityGen;
  if (callState.phase !== "active" || callState.kind !== "muc" || !xmpp) {
    $muteAllOffered.set(false);
    return false;
  }
  const targetRoom = normalizeMucCallRoomJid(callState.peer);
  const targetSid = callState.sid;
  const offered = await discoverRoomCallMuteAll(xmpp, callState.peer);
  if (gen !== availabilityGen) return false;
  const current = $callState.get();
  if (
    current.phase !== "active"
    || current.kind !== "muc"
    || current.sid !== targetSid
    || normalizeMucCallRoomJid(current.peer) !== targetRoom
  ) {
    $muteAllOffered.set(false);
    return false;
  }
  $muteAllOffered.set(offered);
  return offered;
}

export async function runRoomCallMuteAll(
  xmpp: XmppSendIq | null,
  callState: CallState,
): Promise<MuteAllResult | null> {
  if (callState.phase !== "active" || callState.kind !== "muc" || !xmpp) return null;
  if ($muteAllPending.get()) return null;
  $muteAllPending.set(true);
  try {
    const result = await executeRoomCallMuteAll(xmpp, callState.peer);
    toast({
      id: MUTE_ALL_TOAST_ID,
      title: result.message,
      tone: result.noteType === "error" ? "danger" : "neutral",
      duration: MUTE_ALL_TOAST_DURATION_MS,
    });
    return result;
  } catch (err) {
    const message = err instanceof Error && err.message
      ? err.message
      : "Could not mute all participants.";
    toast({
      id: MUTE_ALL_TOAST_ID,
      title: message,
      tone: "danger",
      duration: MUTE_ALL_TOAST_DURATION_MS,
    });
    void refreshMuteAllAvailability(xmpp, $callState.get());
    return null;
  } finally {
    $muteAllPending.set(false);
  }
}

export function handleMutedByModeratorNotice(input: {
  notice: WasmCallNotice;
  from?: string;
  to?: string;
  callState: CallState;
  selfFullJid: string;
}): boolean {
  if (input.notice.code !== MUTED_BY_MODERATOR_CODE) return false;
  const { callState, from, to, selfFullJid } = input;
  if (callState.phase !== "active" || callState.kind !== "muc") return true;
  if (!from || from.includes("/")) return true;
  if (normalizeMucCallRoomJid(from) !== normalizeMucCallRoomJid(callState.peer)) {
    return true;
  }
  const expectedResource = resourceOf(selfFullJid);
  const toResource = to ? resourceOf(to) : "";
  if (!expectedResource || !toResource || toResource !== expectedResource) {
    return true;
  }
  if (to && bareJidKey(to) !== bareJidKey(selfFullJid)) {
    return true;
  }
  const actor = input.notice.values
    .find((entry) => entry.name === "actor")
    ?.value.trim();
  const title = actor ? `${actor} muted your audio` : "A moderator muted your audio";
  toast({
    id: MUTED_BY_MODERATOR_TOAST_ID,
    title,
    tone: "neutral",
    duration: MUTE_ALL_TOAST_DURATION_MS,
  });
  return true;
}
