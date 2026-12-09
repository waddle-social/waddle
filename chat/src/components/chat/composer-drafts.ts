import type { JSONContent } from "@tiptap/core";
import type { InjectionKey } from "vue";
import type { PendingAttachment } from "./composer-attachments";

/** What a composer was holding when the user left its conversation. */
export interface ComposerDraft {
  /** The editor document; `null` when it was empty. */
  doc: JSONContent | null;
  attachments: PendingAttachment[];
}

/** A send that has not settled: where it was sent from and the attachments it carries. */
export interface ComposerSend {
  scope: string | null;
  attachments: PendingAttachment[];
}

/** The signed-in account's key, provided by the chat shell to every composer. */
export const composerAccountKey: InjectionKey<() => string> = Symbol("composerAccountKey");

/** The key a draft is kept under: one account's conversation or thread. */
export function composerDraftScope(accountKey: string, conversation: string): string {
  return `${accountKey}\n${conversation}`;
}

// ponytail: drafts live in memory for the page's lifetime, keyed by account
// and conversation; persist them if drafts should survive a reload.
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

/**
 * Settle a send whose composer no longer shows its conversation (it moved on
 * or unmounted). Sent: the draft kept there went out, so it is dropped.
 * Failed: the kept text stays and the attachments join it for the next visit.
 */
export function settleDetachedSend(sent: ComposerSend, ok: boolean): void {
  if (ok || !sent.scope) {
    revoke(sent.attachments);
    if (sent.scope) discardComposerDraft(sent.scope);
    return;
  }
  // ponytail: a composer already back on this scope does not see these until
  // its next visit; push them into the live composer if that ever matters.
  const kept = drafts.get(sent.scope);
  drafts.set(sent.scope, {
    doc: kept?.doc ?? null,
    attachments: [...sent.attachments, ...(kept?.attachments ?? [])],
  });
}

/** Sign-out: drop every draft `accountKey` kept and release its preview URLs. */
export function clearComposerDrafts(accountKey: string): void {
  const prefix = composerDraftScope(accountKey, "");
  for (const scope of [...drafts.keys()]) if (scope.startsWith(prefix)) discardComposerDraft(scope);
}
