import { atom } from "nanostores";
import { fullJidIdentityKey } from "@/lib/xmpp/jid";

/**
 * Who in the call is a viewer: admitted to watch and listen, not to publish.
 *
 * LiveKit's participant permissions are the source of truth, for the local
 * participant and for everyone else, exactly as on Apple and Android. The
 * local state is set once the room connects (from the join token's grant
 * only if LiveKit reported no permissions) and cleared when the call ends. A
 * voice grant or revoke mid-call changes the permissions, so the state
 * follows it without a rejoin.
 */
type ParticipantMediaPermission = { canPublish: boolean; canSubscribe: boolean };

export function isViewerPermission(permission: ParticipantMediaPermission | null | undefined): boolean {
  return permission != null && permission.canSubscribe && !permission.canPublish;
}

/** Tag shown beside a viewer wherever participants are listed. */
export const CALL_VIEWER_LABEL = "Viewer";
/** The viewer's own status, worded as on Apple and Android. */
export const CALL_VIEWER_STATUS = "Viewer · Listen only";

/** Accessible names of the capture controls a viewer cannot use. Each
 *  starts with the control's visible label (WCAG 2.5.3 Label in Name). */
export const CALL_VIEWER_CONTROL_LABELS = {
  mic: "Mic unavailable: you are a viewer",
  cam: "Camera unavailable: you are a viewer",
  screen: "Share screen unavailable: you are a viewer",
} as const;

export type CallViewerChange = { identity: string; isLocal: boolean; viewer: boolean };

/** True while this device is in the call as a viewer. */
export const $callLocalViewer = atom<boolean>(false);

/** `fullJidIdentityKey` of every viewer in the call, this device included. */
export const $callViewerKeys = atom<ReadonlySet<string>>(new Set());

function setKey(key: string, viewer: boolean): void {
  const current = $callViewerKeys.get();
  if (!key || current.has(key) === viewer) return;
  const next = new Set(current);
  if (viewer) next.add(key);
  else next.delete(key);
  $callViewerKeys.set(next);
}

export function setCallViewer(change: CallViewerChange): void {
  setKey(fullJidIdentityKey(change.identity), change.viewer);
  if (change.isLocal && $callLocalViewer.get() !== change.viewer) {
    $callLocalViewer.set(change.viewer);
  }
}

export function forgetCallViewer(identity: string): void {
  setKey(fullJidIdentityKey(identity), false);
}

export function resetCallViewers(): void {
  if ($callViewerKeys.get().size > 0) $callViewerKeys.set(new Set());
  if ($callLocalViewer.get()) $callLocalViewer.set(false);
}
