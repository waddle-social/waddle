import { atom } from "nanostores";
import { $removeOffered, REMOVE_COMMAND_NODE, withdrawRemovalOffer } from "./call-remove";
import { toast } from "@/ui/toaster";
import { bareJidKey, barePeerJid, parseMucRoomJid } from "@/lib/xmpp/jid";
import { NS_ADHOC_COMMANDS } from "@/lib/xmpp/extension-commands/constants";
import { rawDiscoItems } from "@/lib/xmpp/extension-commands/disco";
import { requireRawIq } from "@/lib/xmpp/extension-commands/transport";
import type { XmppSendIq } from "@/lib/xmpp/extension-commands/types";
import {
  buildCommandIqXml,
  parseCommandIqResult,
} from "@/lib/xmpp/extension-commands/xml";
import { stanzaErrorContext, stanzaErrorText } from "@/lib/xmpp/stanza-error-context";
import { $callState, isSameActiveMucCall, type MucCallRef } from "./call-store";
import { $raiseOffer, RAISE_COMMAND_NODE } from "./call-waiting-room-raise";
import type { CallState } from "./types";

export const MUTE_ALL_COMMAND_NODE = "urn:waddle:call:mute-all:0";

const LOCK_NODES = {
  lock: "urn:waddle:call:lock:0",
  unlock: "urn:waddle:call:unlock:0",
} as const;
type LockAction = keyof typeof LOCK_NODES;
interface LockOffer extends MucCallRef {
  action: LockAction;
}
export const $callLockOffer = atom<LockOffer | null>(null);
export const $callLockPending = atom(false);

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

let discoveryGen = 0;
let offerGen = 0;
let commandGen = 0;
let discoveryRetryTimer: ReturnType<typeof setTimeout> | null = null;

function clearDiscoveryRetryTimer(): void {
  if (discoveryRetryTimer !== null) {
    clearTimeout(discoveryRetryTimer);
    discoveryRetryTimer = null;
  }
}

/** The controls belong to a call or connection that is gone: drop them and what they have under way. */
function withdrawOffers(): void {
  offerGen += 1;
  $callLockOffer.set(null);
  $callLockPending.set(false);
  $raiseOffer.set(null);
  $muteAllOffered.set(false);
  withdrawRemovalOffer();
}

export function resetMuteAllState(): void {
  discoveryGen += 1;
  clearDiscoveryRetryTimer();
  withdrawOffers();
  $muteAllPending.set(false);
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
    const roomKey = bareJidKey(bareRoom);
    return new Set(items.flatMap(item => {
      const address = item.jid && parseMucRoomJid(item.jid);
      return address && bareJidKey(address) === roomKey && item.node ? [item.node] : [];
    }));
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
  if (condition === "forbidden") return stanzaErrorText(err) ?? MUTE_ALL_FORBIDDEN_MESSAGE;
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
  const parsed = parseCommandIqResult(responseXml);
  const note = parsed.notes[0];
  const completed = parsed.status === undefined || parsed.status === "completed";
  const fallbackNoteType = completed ? "info" : "error";
  const noteType = note ? normalizeNoteType(note.type) : fallbackNoteType;
  const message =
    note?.value
    || (completed ? MUTE_ALL_SUCCESS_FALLBACK : MUTE_ALL_GENERIC_ERROR_MESSAGE);
  return { noteType, message };
}

export async function refreshMuteAllAvailability(
  xmpp: XmppSendIq | null,
  callState: CallState,
  options?: { retryDelaysMs?: readonly number[] },
): Promise<void> {
  withdrawOffers();
  await updateOffers(xmpp, callState, options);
}

const sameCall = (a: MucCallRef, b: MucCallRef) => a.room === b.room && a.sid === b.sid && a.identity === b.identity;

/** Ask the room what it offers us, and change only the controls whose offer changed. */
async function updateOffers(
  xmpp: XmppSendIq | null,
  callState: CallState,
  options?: { retryDelaysMs?: readonly number[] },
): Promise<void> {
  const gen = ++discoveryGen;
  clearDiscoveryRetryTimer();
  if (callState.phase !== "active" || callState.kind !== "muc" || !xmpp) return;
  const target: MucCallRef = { room: bareJidKey(callState.peer), sid: callState.sid, identity: callState.join.identity };
  const retryDelays = options?.retryDelaysMs ?? DEFAULT_DISCOVERY_RETRY_DELAYS_MS;

  const attempt = async (retryIndex: number): Promise<void> => {
    try {
      const offered = await discoverHostCommands(xmpp, callState.peer);
      if (gen !== discoveryGen) return;
      if (!isSameActiveMucCall(target)) {
        $muteAllOffered.set(false);
        return;
      }
      $muteAllOffered.set(offered.has(MUTE_ALL_COMMAND_NODE));
      $removeOffered.set(offered.has(REMOVE_COMMAND_NODE));
      const raise = $raiseOffer.get();
      if (!offered.has(RAISE_COMMAND_NODE)) $raiseOffer.set(null);
      else if (!raise || !sameCall(raise, target)) $raiseOffer.set({ ...target });
      const lock = offered.has(LOCK_NODES.lock);
      const action = lock === offered.has(LOCK_NODES.unlock) ? undefined : lock ? "lock" : "unlock";
      const lockOffer = $callLockOffer.get();
      if (lockOffer?.action !== action || (lockOffer && !sameCall(lockOffer, target))) {
        $callLockOffer.set(action ? { action, ...target } : null);
        $callLockPending.set(false);
      }
    } catch {
      if (gen !== discoveryGen) return;
      if (!isSameActiveMucCall(target)) {
        $muteAllOffered.set(false);
        return;
      }
      const delay = retryDelays[retryIndex];
      if (delay === undefined) return;
      discoveryRetryTimer = setTimeout(() => {
        discoveryRetryTimer = null;
        if (gen !== discoveryGen || !isSameActiveMucCall(target)) {
          return;
        }
        void attempt(retryIndex + 1);
      }, delay);
    }
  };

  await attempt(0);
}

/**
 * Discover the host commands of the running room call again whenever its room
 * tells that its settings changed: which waiting-room levels a moderator can
 * raise the call to depends on the room's own. Returns how to stop.
 */
export function rediscoverOnRoomSettingsChange(client: {
  onRoomSettingsChanged(hook: (roomJid: string) => void): () => void;
  callCommandTransport(): XmppSendIq | null;
}): () => void {
  return client.onRoomSettingsChanged((roomJid) => {
    const call = $callState.get();
    if (call.phase !== "active" || call.kind !== "muc" || bareJidKey(call.peer) !== bareJidKey(roomJid)) return;
    void updateOffers(client.callCommandTransport(), call);
  });
}

export async function runRoomCallMuteAll(
  xmpp: XmppSendIq | null,
  callState: CallState,
): Promise<void> {
  if (callState.phase !== "active" || callState.kind !== "muc" || !xmpp) return;
  if ($muteAllPending.get()) return;
  const command = ++commandGen;
  const gen = offerGen;
  const target: MucCallRef = { room: bareJidKey(callState.peer), sid: callState.sid, identity: callState.join.identity };
  const current = () => gen === offerGen && isSameActiveMucCall(target);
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

/** Send only the advertised action. Another moderator may already have changed the lock. */
export async function runRoomCallLock(xmpp: XmppSendIq, action: LockAction): Promise<void> {
  const offer = $callLockOffer.get();
  if (offer?.action !== action || $callLockPending.get()) return;
  const { room } = offer;
  const current = () => $callLockOffer.get() === offer && isSameActiveMucCall(offer);
  if (!current()) return;
  $callLockPending.set(true);
  try {
    const send = requireRawIq(xmpp);
    const result = parseCommandIqResult(await send(buildCommandIqXml(room, LOCK_NODES[action], "execute")));
    if (!current()) return;
    if (result.status !== "completed" || result.notes.some(note => note.type === "error")) {
      throw new Error("Call lock change refused");
    }
    const note = result.notes[0];
    toast({
      title: note?.value || (action === "lock" ? "Call locked." : "Call unlocked."),
      tone: toastToneForNote(normalizeNoteType(note?.type)),
    });
  } catch (err) {
    if (!current()) return;
    const title = stanzaErrorCondition(err) === "forbidden"
      ? stanzaErrorText(err) ?? "Only moderators can lock or unlock this call."
      : "Could not confirm the call lock. Check the controls before trying again.";
    toast({ title, tone: "danger" });
  } finally {
    if (current()) await refreshMuteAllAvailability(xmpp, $callState.get());
  }
}
