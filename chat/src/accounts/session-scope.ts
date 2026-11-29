import type { WaddleSession } from "@/lib/server-auth";

/**
 * The key every account-scoped store, queue, cursor and tag uses for a
 * session. A session without one (a raw wire response, as tests build) falls
 * back to its bare JID, which is only unique within one server.
 */
export function sessionAccountKey(session: Pick<WaddleSession, "jid" | "account_key">): string {
  if (session.account_key) return session.account_key;
  const slash = session.jid.indexOf("/");
  return (slash === -1 ? session.jid : session.jid.slice(0, slash)).toLowerCase();
}
