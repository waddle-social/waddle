import { atom } from "nanostores";
import { $removeOffered, REMOVE_COMMAND_NODE } from "./call-remove";
import { toast } from "@/ui/toaster";
import { barePeerJid } from "@/lib/xmpp/jid";
import { NS_ADHOC_COMMANDS } from "@/lib/xmpp/extension-commands/constants";
import { rawDiscoItems } from "@/lib/xmpp/extension-commands/disco";
import { requireRawIq } from "@/lib/xmpp/extension-commands/transport";
import type { XmppSendIq } from "@/lib/xmpp/extension-commands/types";
import {
  buildCommandIqXml,
  parseCommandIqResponse,
} from "@/lib/xmpp/extension-commands/xml";
import { stanzaErrorContext } from "@/lib/xmpp/stanza-error-context";
import { $callState } from "./call-store";
import { normalizeMucCallRoomJid } from "./muc-call-presence";
import type { CallState } from "./types";

export const MUTE_ALL_COMMAND_NODE = "urn:waddle:call:mute-all:0";

const MUTE_ALL_TOAST_ID = "call-mute-all-result";
const MUTE_ALL_TOAST_DURATION_MS = 5_000;
const DEFAULT_DISCOVERY_RETRY_DELAYS_MS: readonly number[] = [1_000, 2_000, 4_000];

const MUTE_ALL_SUCCESS_FALLBACK = "Muted everyone except moderators.";
const MUTE_ALL_FORBIDDEN_MESSAGE = "Only moderators can mute everyone.";
const MUTE_ALL_NO_CALL_MESSAGE = "There is no call to mute.";
const MUTE_ALL_GENERIC_ERROR_MESSAGE = "Could not mute everyone. Try again.";

type MuteAllNoteType = "info" | "warn" | "error";

export interface MuteAllResult {
  noteType: MuteAllNoteType;
  message: string;
}

/** True while the active room call's room advertises `urn:waddle:call:mute-all:0` to us. */
export const $muteAllOffered = atom<boolean>(false);

/** True while a mute-all command IQ is in flight. */
export const $muteAllPending = atom<boolean>(false);

let availabilityGen = 0;
let commandGen = 0;
let discoveryRetryTimer: ReturnType<typeof setTimeout> | null = null;

function clearDiscoveryRetryTimer(): void {
  if (discoveryRetryTimer !== null) {
    clearTimeout(discoveryRetryTimer);
    discoveryRetryTimer = null;
  }
}

export function resetMuteAllState(): void {
  availabilityGen += 1;
  clearDiscoveryRetryTimer();
  $muteAllOffered.set(false);
  $muteAllPending.set(false);
  $removeOffered.set(false);
}

async function discoverHostCommands(
  xmpp: XmppSendIq,
  roomJid: string,
): Promise<Set<string>> {
  const bareRoom = barePeerJid(roomJid).trim();
  if (!bareRoom) return new Set();
  try {
    const items = await rawDiscoItems(xmpp, bareRoom, NS_ADHOC_COMMANDS, {
      throwOnError: true,
    });
    return new Set(items.flatMap(item => item.jid === bareRoom && item.node ? [item.node] : []));
  } catch (err) {
    // The server answers item-not-found when the room offers us no
    // command. That is a definite "not offered"; retry anything else.
    if (DEFINITE_REFUSALS.has(stanzaErrorCondition(err) ?? "")) return new Set();
    throw err;
  }
}

export async function discoverRoomCallMuteAll(xmpp: XmppSendIq, roomJid: string): Promise<boolean> {
  return (await discoverHostCommands(xmpp, roomJid)).has(MUTE_ALL_COMMAND_NODE);
}

const DEFINITE_REFUSALS = new Set(["item-not-found", "forbidden", "feature-not-implemented"]);

function normalizeNoteType(type?: string): MuteAllNoteType {
  if (type === "warn" || type === "error" || type === "info") return type;
  return "info";
}

function toastToneForNote(noteType: MuteAllNoteType): "neutral" | "warning" | "danger" {
  if (noteType === "warn") return "warning";
  if (noteType === "error") return "danger";
  return "neutral";
}

function extractErrorConditionFromXml(xml: string): string | undefined {
  if (!/<iq\b[^>]*type=["']error["']/i.test(xml)) return undefined;
  if (/<forbidden\b/i.test(xml)) return "forbidden";
  if (/<item-not-found\b/i.test(xml)) return "item-not-found";
  return "unknown";
}

function errorText(err: unknown): string {
  if (err instanceof Error) return err.message;
  return typeof err === "string" ? err : "";
}

function stanzaErrorCondition(err: unknown): string | undefined {
  const fromContext = stanzaErrorContext(err).condition;
  if (fromContext) return fromContext;
  const text = errorText(err);
  if (!text) return undefined;
  const lower = text.toLowerCase();
  if (lower.includes("forbidden")) return "forbidden";
  if (lower.includes("item-not-found")) return "item-not-found";
  return undefined;
}

function friendlyMuteAllErrorMessage(err: unknown): string {
  const condition = stanzaErrorCondition(err);
  if (condition === "forbidden") return MUTE_ALL_FORBIDDEN_MESSAGE;
  if (condition === "item-not-found") return MUTE_ALL_NO_CALL_MESSAGE;
  return MUTE_ALL_GENERIC_ERROR_MESSAGE;
}

export async function executeRoomCallMuteAll(
  xmpp: XmppSendIq,
  roomJid: string,
): Promise<MuteAllResult> {
  const bareRoom = barePeerJid(roomJid).trim();
  if (!bareRoom) {
    throw new Error("missing-room");
  }
  const sendRawIq = requireRawIq(xmpp);
  const iqXml = buildCommandIqXml(bareRoom, MUTE_ALL_COMMAND_NODE, "execute");
  const responseXml = await sendRawIq(iqXml);
  const xmlCondition = extractErrorConditionFromXml(responseXml);
  if (xmlCondition) {
    throw Object.assign(new Error(xmlCondition), { condition: xmlCondition });
  }
  const parsed = parseCommandIqResponse(responseXml);
  const note = parsed.notes[0];
  const completed = parsed.status === undefined || parsed.status === "completed";
  const fallbackNoteType = completed ? "info" : "error";
  const noteType = note ? normalizeNoteType(note.type) : fallbackNoteType;
  const message =
    note?.value
    || (completed ? MUTE_ALL_SUCCESS_FALLBACK : MUTE_ALL_GENERIC_ERROR_MESSAGE);
  return { noteType, message };
}

function isSameActiveMucCall(targetRoom: string, targetSid: string): boolean {
  const current = $callState.get();
  return (
    current.phase === "active"
    && current.kind === "muc"
    && current.sid === targetSid
    && normalizeMucCallRoomJid(current.peer) === targetRoom
  );
}

export async function refreshMuteAllAvailability(
  xmpp: XmppSendIq | null,
  callState: CallState,
  options?: { retryDelaysMs?: readonly number[] },
): Promise<void> {
  const gen = ++availabilityGen;
  $muteAllOffered.set(false);
  $removeOffered.set(false);
  clearDiscoveryRetryTimer();
  if (callState.phase !== "active" || callState.kind !== "muc" || !xmpp) return;
  const targetRoom = normalizeMucCallRoomJid(callState.peer);
  const targetSid = callState.sid;
  const retryDelays = options?.retryDelaysMs ?? DEFAULT_DISCOVERY_RETRY_DELAYS_MS;

  const attempt = async (retryIndex: number): Promise<void> => {
    try {
      const offered = await discoverHostCommands(xmpp, callState.peer);
      if (gen !== availabilityGen) return;
      if (!isSameActiveMucCall(targetRoom, targetSid)) {
        $muteAllOffered.set(false);
        return;
      }
      $muteAllOffered.set(offered.has(MUTE_ALL_COMMAND_NODE));
      $removeOffered.set(offered.has(REMOVE_COMMAND_NODE));
    } catch {
      if (gen !== availabilityGen) return;
      if (!isSameActiveMucCall(targetRoom, targetSid)) {
        $muteAllOffered.set(false);
        return;
      }
      const delay = retryDelays[retryIndex];
      if (delay === undefined) return;
      discoveryRetryTimer = setTimeout(() => {
        discoveryRetryTimer = null;
        if (gen !== availabilityGen || !isSameActiveMucCall(targetRoom, targetSid)) {
          return;
        }
        void attempt(retryIndex + 1);
      }, delay);
    }
  };

  await attempt(0);
}

export async function runRoomCallMuteAll(
  xmpp: XmppSendIq | null,
  callState: CallState,
): Promise<void> {
  if (callState.phase !== "active" || callState.kind !== "muc" || !xmpp) return;
  if ($muteAllPending.get()) return;
  const command = ++commandGen;
  const gen = availabilityGen;
  const targetRoom = normalizeMucCallRoomJid(callState.peer);
  const current = () => gen === availabilityGen && isSameActiveMucCall(targetRoom, callState.sid);
  $muteAllPending.set(true);
  try {
    const result = await executeRoomCallMuteAll(xmpp, callState.peer);
    if (!current()) return;
    toast({
      id: MUTE_ALL_TOAST_ID,
      title: result.message,
      tone: toastToneForNote(result.noteType),
      duration: MUTE_ALL_TOAST_DURATION_MS,
    });
  } catch (err) {
    if (!current()) return;
    toast({
      id: MUTE_ALL_TOAST_ID,
      title: friendlyMuteAllErrorMessage(err),
      tone: "danger",
      duration: MUTE_ALL_TOAST_DURATION_MS,
    });
    void refreshMuteAllAvailability(xmpp, $callState.get());
  } finally {
    if (command === commandGen) $muteAllPending.set(false);
  }
}
