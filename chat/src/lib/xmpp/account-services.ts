/**
 * The services the account's own domain lists, as the shared Rust
 * client discovers them (wasm `account_services`, cached per session).
 * `push`, `community` and `calls` are absent when the deployment lists
 * no such service; the Rust resolver already falls back to the
 * conventional `<name>.<domain>` when discovery cannot say, so nothing
 * here derives an address from the account domain.
 */
export type AccountServices = {
  muc: string;
  spaces: string;
  push?: string;
  community?: string;
  calls?: string;
};

function serviceJid(value: unknown): string | undefined {
  return typeof value === "string" && value.trim() && !value.includes("@") ? value.trim() : undefined;
}

/** Read the wasm result; `null` when it is not the documented shape. */
export function parseAccountServices(value: unknown): AccountServices | null {
  if (!value || typeof value !== "object") return null;
  const raw = value as Record<string, unknown>;
  const muc = serviceJid(raw.muc);
  const spaces = serviceJid(raw.spaces);
  if (!muc || !spaces) return null;
  const push = serviceJid(raw.push);
  const community = serviceJid(raw.community);
  const calls = serviceJid(raw.calls);
  return {
    muc,
    spaces,
    ...(push ? { push } : {}),
    ...(community ? { community } : {}),
    ...(calls ? { calls } : {}),
  };
}
