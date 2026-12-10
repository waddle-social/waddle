import type { OccupantAuthority } from "@/lib/xmpp-client";

/**
 * Whether an occupant may delete other people's messages in a room
 * (XEP-0425). The room acts on the moderator role, which owners and admins
 * hold while present; the affiliation covers a role not yet reported.
 */
export function canModerateMessages(authority: OccupantAuthority | null | undefined): boolean {
  if (!authority) return false;
  return authority.role === "moderator" || authority.affiliation === "owner" || authority.affiliation === "admin";
}
