/**
 * Chat-side typed mirror of the XEP-0292 vCard4 payload exchanged with the wasm
 * client over the `fetch_vcard4` / `publish_vcard4` JSI boundary. The wasm side
 * carries a `WaddleVCard4` struct (see `chat/src/lib/xmpp/wasm-types.ts`) and
 * the typed Rust `VCard4` in `waddle-xmpp-client::xep::xep0292`.
 *
 * Every property is optional. Empty strings are treated as "unset" by the
 * editor and translate to `undefined` on the wire — empty `<text/>` round-trips
 * would otherwise persist whitespace and shadow a real value.
 *
 * The display name (`fn`) and picture (`photo`) come from the account's
 * identity provider. They are read here, but never published: the server keeps
 * them when a publish leaves them out and refuses a publish that changes them.
 *
 * `pronouns` corresponds to the XEP-0292 `PRONOUNS` property. The wasm boundary
 * always carries the field, but older servers may drop it on publish until the
 * server-side support lands.
 */
export interface VCard4Profile {
  /** Display name from the identity provider; read-only. */
  fullName?: string;
  nickname?: string;
  pronouns?: string;
  note?: string;
  url?: string;
  /** Picture URI from the identity provider; read-only. */
  photoUri?: string;
}

/** The vCard4 fields the user owns and may publish. */
export type VCard4Edit = Pick<VCard4Profile, "nickname" | "pronouns" | "note" | "url">;

/** Mutable draft used by the editor while the user is typing. */
export interface VCard4Draft {
  nickname: string;
  pronouns: string;
  note: string;
  url: string;
}

/** Returns a fresh draft seeded from `profile`, defaulting absent fields to "". */
export function draftFromProfile(profile: VCard4Profile | null): VCard4Draft {
  return {
    nickname: profile?.nickname ?? "",
    pronouns: profile?.pronouns ?? "",
    note: profile?.note ?? "",
    url: profile?.url ?? "",
  };
}

/** Snapshots a draft as the user-owned fields, trimming whitespace and dropping empties. */
export function profileFromDraft(draft: VCard4Draft): VCard4Edit {
  const profile: VCard4Edit = {};
  const apply = (key: keyof VCard4Edit, value: string) => {
    const trimmed = value.trim();
    if (trimmed) profile[key] = trimmed;
  };
  apply("nickname", draft.nickname);
  apply("pronouns", draft.pronouns);
  apply("note", draft.note);
  apply("url", draft.url);
  return profile;
}

/** Returns `true` when the two profiles carry identical user-owned values. */
export function profilesEqual(a: VCard4Edit, b: VCard4Edit): boolean {
  return (
    (a.nickname ?? "") === (b.nickname ?? "") &&
    (a.pronouns ?? "") === (b.pronouns ?? "") &&
    (a.note ?? "") === (b.note ?? "") &&
    (a.url ?? "") === (b.url ?? "")
  );
}
