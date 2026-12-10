import { css, cx } from "styled-system/css";
import { btn, input, tag } from "styled-system/recipes";

/** Shared admin layout classes (App-Admin / Admin-Spaces / Admin-Channels boards). */
export const adminClasses = {
  /** Labelled control: label text above, input below. */
  field: css({ display: "flex", flexDirection: "column", gap: "1.5", minWidth: 0, font: "600 {fontSizes.xs}/{lineHeights.xs} {fonts.body}", color: "fg.muted" }),
  input: cx(input(), css({ width: "100%", color: "fg", fontWeight: 400 })),
  textarea: cx(input(), css({ width: "100%", height: "auto", minHeight: "72px", py: "2.5", color: "fg", font: "400 {fontSizes.sm}/{lineHeights.sm} {fonts.body}", resize: "vertical" })),
  smallSelect: cx(input(), css({ height: "rowH", minHeight: "rowH", width: "120px", flex: "none", fontSize: "xs" })),
  search: cx(input(), css({ width: "100%", maxWidth: "480px" })),
  alert: css({ padding: "{spacing.2.5} {spacing.4}", borderRadius: "control", border: "1px solid {colors.danger}", bg: "danger.subtle", color: "fg", fontSize: "sm", lineHeight: "sm" }),
  list: css({ display: "flex", flexDirection: "column", margin: 0, padding: 0, listStyle: "none", border: "1px solid {colors.border.soft}", borderRadius: "panel", bg: "surface", overflow: "hidden", "& > li + li": { borderTop: "1px solid {colors.border.soft}" } }),
  row: css({
    display: "flex",
    alignItems: "center",
    gap: "3",
    width: "100%",
    padding: "{spacing.3} {spacing.4}",
    border: 0,
    bg: "transparent",
    color: "fg",
    font: "inherit",
    textAlign: "left",
    "&:is(button)": { cursor: "pointer", _hover: { bg: "state.hover" } },
    _narrow: { flexWrap: "wrap" },
  }),
  rowMain: css({ flex: 1, minWidth: 0, display: "flex", flexDirection: "column", gap: "0.5", fontSize: "sm", lineHeight: "sm" }),
  rowTitle: css({ display: "flex", alignItems: "center", gap: "1.5", flexWrap: "wrap", minWidth: 0, fontWeight: 700 }),
  truncate: css({ overflow: "hidden", textOverflow: "ellipsis", whiteSpace: "nowrap" }),
  jid: css({ font: "400 {fontSizes.xs}/{lineHeights.xs} {fonts.mono}", color: "fg.muted", overflow: "hidden", textOverflow: "ellipsis", whiteSpace: "nowrap" }),
  sub: css({ textStyle: "caption", color: "fg.muted", overflow: "hidden", textOverflow: "ellipsis", whiteSpace: "nowrap" }),
  meta: css({ textStyle: "caption", color: "fg.muted", whiteSpace: "nowrap" }),
  tag: tag(),
  more: cx(btn(), css({ alignSelf: "center" })),
  /** Drawer body and its sections. */
  drawerBody: css({ display: "flex", flexDirection: "column", gap: "4", padding: "{spacing.1} {spacing.4} {spacing.6}" }),
  section: css({ display: "flex", flexDirection: "column", gap: "3", pt: "4", borderTop: "1px solid {colors.border.soft}", "& h3": { margin: 0, font: "700 {fontSizes.md}/{lineHeights.md} {fonts.display}" } }),
  danger: css({ display: "flex", flexDirection: "column", gap: "3", padding: "4", borderRadius: "control", border: "1px solid {colors.danger}", bg: "danger.subtle", "& h3": { margin: 0, font: "700 {fontSizes.md}/{lineHeights.md} {fonts.display}", color: "danger.text" }, "& p": { margin: 0, fontSize: "xs", lineHeight: "xs" } }),
  /** Small row inside a drawer list (member role, affiliation, occupant). */
  subRow: css({ display: "flex", alignItems: "center", gap: "3", py: "2", borderTop: "1px solid {colors.border.soft}", _first: { borderTop: 0 } }),
  grid2: css({ display: "grid", gridTemplateColumns: "1fr 1fr", gap: "3", _narrow: { gridTemplateColumns: "1fr" } }),
  plain: css({ margin: 0, padding: 0, listStyle: "none", display: "flex", flexDirection: "column" }),
  grow: css({ flex: 1, minWidth: 0 }),
  srOnly: css({ srOnly: true }),
  start: css({ alignSelf: "flex-start" }),
  drawerWidth: css({ width: "min(100vw, {sizes.dialog.md})" }),
  drawerTitle: css({ display: "block", font: "700 {fontSizes.xl}/{lineHeights.xl} {fonts.display}", overflow: "hidden", textOverflow: "ellipsis", whiteSpace: "nowrap" }),
};

/** Display label for a room or space role; "outcast" is the wire value for a ban, "none" for no role. */
export function affiliationLabel(value: string): string {
  if (value === "outcast") return "Banned";
  if (value === "none") return "No role";
  return value.charAt(0).toUpperCase() + value.slice(1);
}

/** A role change that is asked first: making an owner, banning, or taking the role away. Member and admin apply at once. */
export function roleChangeConfirmation(jid: string, role: string, place: "room" | "space"): { title: string; message: string; confirmLabel: string; destructive: boolean } | null {
  switch (role) {
    case "owner":
      return { title: "Make owner?", message: `${jid} will be able to change this ${place}'s settings and roles, and delete it.`, confirmLabel: "Make owner", destructive: false };
    case "outcast":
      return { title: "Ban member?", message: `${jid} is removed from the ${place} and can't join again until the ban is lifted.`, confirmLabel: "Ban member", destructive: true };
    case "none":
      return { title: "Remove role?", message: `${jid} loses their role in this ${place}. If it is private, they can't join again until someone adds them.`, confirmLabel: "Remove role", destructive: true };
    default:
      return null;
  }
}
