// The tile a server or Space shows until it publishes an image of its own
// (XEP-0503 avatar items): its first letter on one of four tints. The tint
// is a hash of the name, so a name keeps its colour on every device and
// neighbouring names tell apart at a glance.

type TileTint = "action" | "gold" | "live" | "success";

const TINTS: readonly TileTint[] = ["action", "gold", "live", "success"];

interface GeneratedTile {
  initial: string;
  tint: TileTint;
}

export function generatedTile(name: string): GeneratedTile {
  const trimmed = name.trim();
  let hash = 0;
  for (const char of trimmed.toLowerCase()) {
    hash = (Math.imul(hash, 31) + (char.codePointAt(0) ?? 0)) & 0x7fffffff;
  }
  const first = trimmed.length > 0 ? [...trimmed][0]! : "?";
  return { initial: first.toUpperCase(), tint: TINTS[hash % TINTS.length]! };
}
