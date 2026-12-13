import { map } from "nanostores";
import { bareJidKey } from "@/lib/xmpp/jid";
import type { MucRole } from "@/lib/xmpp/types";

/**
 * Our own live MUC role per normalized bare room JID, fed by self-presence
 * stanzas (`ownRoomRole` on `BrowserXmppClient`).
 */
export const $ownRoomRoleByRoom = map<Record<string, MucRole>>({});

export function setOwnRoomRole(roomJid: string, role: MucRole | null): void {
  const room = bareJidKey(roomJid);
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

export function clearOwnRoomRoles(): void {
  if (Object.keys($ownRoomRoleByRoom.get()).length === 0) return;
  $ownRoomRoleByRoom.set({});
}
