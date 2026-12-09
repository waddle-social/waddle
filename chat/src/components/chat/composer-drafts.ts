import type { JSONContent } from "@tiptap/core";
import type { PendingAttachment } from "./composer-attachments";

/** What a composer was holding when the user left its conversation. */
export interface ComposerDraft {
  /** The editor document; `null` when it was empty. */
  doc: JSONContent | null;
  attachments: PendingAttachment[];
}

// ponytail: drafts live in memory for the page's lifetime, keyed by
// conversation only; persist per account if drafts should survive a reload.
const drafts = new Map<string, ComposerDraft>();

function revoke(attachments: PendingAttachment[]) {
  for (const attachment of attachments) URL.revokeObjectURL(attachment.previewUrl);
}

/** Keep `draft` for `scope`, replacing (and releasing) what was kept before. */
export function stashComposerDraft(scope: string, draft: ComposerDraft): void {
  const kept = new Set(draft.attachments.map((attachment) => attachment.id));
  revoke((drafts.get(scope)?.attachments ?? []).filter((attachment) => !kept.has(attachment.id)));
  if (draft.doc || draft.attachments.length > 0) drafts.set(scope, draft);
  else drafts.delete(scope);
}

/** Hand the kept draft back to a composer; the caller owns its attachments. */
export function takeComposerDraft(scope: string): ComposerDraft | null {
  const draft = drafts.get(scope) ?? null;
  drafts.delete(scope);
  return draft;
}

/** Drop the kept draft (it was sent) and release its preview URLs. */
export function discardComposerDraft(scope: string): void {
  revoke(drafts.get(scope)?.attachments ?? []);
  drafts.delete(scope);
}
