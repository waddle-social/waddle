import type { BroadcastShow } from "./effective-show";

/** Every presence value the UI names: outbound Shows plus a contact's `online` / `offline`. */
export type PresenceShow = BroadcastShow | "online" | "offline";

const LABELS: Record<PresenceShow, string> = {
  available: "Online",
  online: "Online",
  chat: "Free to chat",
  away: "Away",
  xa: "Away",
  dnd: "Do not disturb",
  offline: "Offline",
};

/** The one user-facing name for a presence state, in sentence case. */
export function presenceLabel(show: PresenceShow): string {
  return LABELS[show];
}
