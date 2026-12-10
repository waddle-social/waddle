// ProseMirror prevents the default of every Escape it sees, used or not
// (prosemirror-view `captureKeyDown`), so `defaultPrevented` alone cannot say
// whether an editor did something with the key. An editor that had nothing
// to cancel declines it here, and the page's Escape handlers go by that.
const declined = new WeakSet<Event>();

/** An editor saw this Escape and had nothing to dismiss or cancel. */
export function declineEscape(event: Event): void {
  declined.add(event);
}

/** Whether something under the caret already acted on this Escape. */
export function isEscapeUsed(event: Event): boolean {
  return event.defaultPrevented && !declined.has(event);
}

/** Act on this Escape: later handlers see it as used. */
export function claimEscape(event: Event): void {
  declined.delete(event);
  event.preventDefault();
}
