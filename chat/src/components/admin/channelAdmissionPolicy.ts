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
 * How a room's settings read as that choice. A room that is members only, or
 * not listed, is private; unset settings are the server's default, public.
 */
export function roomAccessOf(policy: { isPublic?: boolean | null; membersOnly?: boolean | null }): RoomAccess {
  return policy.membersOnly || policy.isPublic === false ? "private" : "public";
}

/** The settings a choice stands for: public is listed and open, private is unlisted and members only. */
export function policyForRoomAccess(access: RoomAccess): ChannelAdmissionPolicy {
  return access === "public"
    ? { isPublic: true, membersOnly: false }
    : { isPublic: false, membersOnly: true };
}
