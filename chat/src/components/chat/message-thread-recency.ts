import { timeAgo } from "@/channels/timeline";

/**
 * Relative-time hint for a thread's last reply ("2 minutes ago"), so the
 * eye can triage threads without opening them. Empty when unknown.
 */
export function formatThreadRecency(iso: string | null | undefined): string {
  if (!iso) return "";
  const at = new Date(iso).getTime();
  return Number.isNaN(at) || at > Date.now() ? "" : timeAgo(at);
}
