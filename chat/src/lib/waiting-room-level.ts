/** Who waits for a moderator before entering a room's call, lowest first. */
export type WaitingRoomLevel = "off" | "outsiders" | "everyone";

export interface WaitingRoomChoice {
  value: WaitingRoomLevel;
  label: string;
  /** Who waits and who walks in. */
  hint: string;
}

/** Every level, lowest first. Guests wait at each of them. */
export const WAITING_ROOM_LEVELS: readonly WaitingRoomChoice[] = [
  { value: "off", label: "Off", hint: "Only guests wait. Everyone else walks in." },
  {
    value: "outsiders",
    label: "Outsiders",
    hint: "Guests and people from other servers wait. Everyone on this room’s own server walks in, and so do the room’s members.",
  },
  { value: "everyone", label: "Everyone", hint: "Everyone waits, guests included. Only the room’s moderators walk in." },
];

/** The level a wire value names; `undefined` for none or one we do not know. */
export function waitingRoomLevel(value: string | undefined): WaitingRoomLevel | undefined {
  return WAITING_ROOM_LEVELS.find((level) => level.value === value)?.value;
}
