/** The two standard room settings behind who can find and join a room. */
export interface ChannelAdmissionPolicy {
  /** Listed in discovery (`muc#roomconfig_publicroom`). */
  isPublic: boolean;
  /** Only members may enter (`muc#roomconfig_membersonly`). */
  membersOnly: boolean;
}

/** The one choice the UI offers over those two settings. */
export type RoomAccess = "public" | "private";

/** Label and one-sentence meaning of each choice, in the order offered. */
export const ROOM_ACCESS_OPTIONS: ReadonlyArray<{ value: RoomAccess; label: string; hint: string }> = [
  { value: "public", label: "Public", hint: "Anyone can find and join it." },
  { value: "private", label: "Private", hint: "Only people who are added can find and join it." },
];

/**
 * How a room's settings read as that choice; unset settings are the server's
 * default, public. `null` for a mix the choice cannot express (listed but
 * members only, or unlisted but open), which `customRoomAccessNote` words.
 */
export function roomAccessOf(policy: { isPublic?: boolean | null; membersOnly?: boolean | null }): RoomAccess | null {
  const listed = policy.isPublic !== false;
  const membersOnly = !!policy.membersOnly;
  if (listed === membersOnly) return null;
  return listed ? "public" : "private";
}

/** One line for a room whose settings are neither choice; `null` when they are one. */
export function customRoomAccessNote(policy: { isPublic?: boolean | null; membersOnly?: boolean | null }): string | null {
  if (roomAccessOf(policy)) return null;
  return policy.membersOnly
    ? "Custom: listed but members only."
    : "Custom: unlisted but open to anyone with the address.";
}

/** The settings a choice stands for: public is listed and open, private is unlisted and members only. */
export function policyForRoomAccess(access: RoomAccess): ChannelAdmissionPolicy {
  return access === "public"
    ? { isPublic: true, membersOnly: false }
    : { isPublic: false, membersOnly: true };
}
