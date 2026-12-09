import { css, cx } from "styled-system/css";
import { btn, floe, iconbtn, kicker, toast } from "styled-system/recipes";

/**
 * Part classes for anatomies the Polar Huddle preset styles as one block:
 * a toast (`toast` recipe) and a content card (`floe` recipe) with its
 * kicker / title / body / footer. Plain `css()` so chat adds no recipes.
 */
export const toastClasses = {
  root: cx(toast(), css({ alignItems: "flex-start", minWidth: "min(320px, calc(100vw - {spacing.8}))", maxWidth: "400px" })),
  title: css({ font: "700 {fontSizes.sm}/{lineHeights.sm} {fonts.body}", color: "fg" }),
  description: css({ textStyle: "caption", color: "fg.muted" }),
  actionTrigger: cx(btn({ variant: "primary", size: "sm" }), css({ borderRadius: "pill" })),
  closeTrigger: iconbtn({ size: "sm" }),
};

export type CardTone = "live" | "active" | "warning" | "quiet";

const cardParts = {
  kicker: kicker(),
  title: css({ margin: 0, textStyle: "subtitle", color: "fg" }),
  body: css({ margin: 0, fontSize: "sm", lineHeight: "sm", color: "fg.muted" }),
  footer: css({ display: "flex", alignItems: "center", gap: "2", mt: "auto" }),
};

const CARD_ROOT: Record<CardTone, string> = {
  live: cx(floe(), css({ bg: "live.subtle", borderColor: "live" })),
  active: cx(floe(), css({ borderColor: "action.text" })),
  warning: cx(floe(), css({ borderColor: "warning" })),
  quiet: floe(),
};
const LIVE_KICKER = css({ color: "live.text" });

/** A content card: `live` (aurora, happening now), `active`, `warning` or `quiet`. */
export function cardClasses(tone: CardTone = "quiet") {
  return {
    ...cardParts,
    root: CARD_ROOT[tone],
    kicker: tone === "live" ? cx(cardParts.kicker, LIVE_KICKER) : cardParts.kicker,
  };
}

/** Eyebrow label in the live colour ("Happening now", "Live now"). */
export const liveKicker = cx(kicker(), LIVE_KICKER);

/**
 * Dialog layout inside `AppDialog` (the preset `dialog` recipe's head /
 * body / foot, with the padding moved onto the parts so a body can scroll).
 * Every dialog uses these: one `title` heading, a 40px close button in the
 * head, fields 16px apart in the body, buttons 8px apart in the foot.
 */
export const dialogParts = {
  head: css({ display: "flex", alignItems: "center", gap: "2", padding: "{spacing.5} {spacing.5} 0 {spacing.6}", "& h2": { margin: 0, flex: 1, minWidth: 0, textStyle: "title" } }),
  body: css({ display: "flex", flexDirection: "column", gap: "4", padding: "{spacing.4} {spacing.6}", overflowY: "auto", minHeight: 0, color: "fg.muted" }),
  foot: css({ display: "flex", justifyContent: "flex-end", alignItems: "center", gap: "2", padding: "{spacing.2} {spacing.6} {spacing.6}" }),
};

/**
 * An inline result or status strip: subtle ground, hairline edge, caption
 * text. `data-tone` is `danger`, `warning` or absent (neutral).
 */
export const noticeClass = css({
  "--notice-edge": "{colors.border.soft}",
  "--notice-bg": "{colors.surface.2}",
  "&[data-tone=danger]": { "--notice-edge": "{colors.danger}", "--notice-bg": "{colors.danger.subtle}" },
  "&[data-tone=warning]": { "--notice-edge": "{colors.warning}", "--notice-bg": "{colors.warning.subtle}" },
  display: "flex",
  flexDirection: "column",
  alignItems: "flex-start",
  gap: "1",
  padding: "{spacing.2.5} {spacing.3}",
  border: "1px solid var(--notice-edge)",
  borderRadius: "control",
  bg: "var(--notice-bg)",
  color: "fg",
  textStyle: "caption",
  "& p": { margin: 0 },
});
