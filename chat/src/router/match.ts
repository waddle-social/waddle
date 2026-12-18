import { adminRoute } from "./routes/admin";
import { channelExtensionRoute } from "./routes/channel-extension";
import { channelRoute } from "./routes/channel";
import { dmListRoute } from "./routes/dm-list";
import { dmRoute } from "./routes/dm";
import { eventsRoute } from "./routes/events";
import { feedRoute } from "./routes/feed";
import { groupDmRoomRoute } from "./routes/group-dm-room";
import { homeRoute } from "./routes/home";
import { meetRoute } from "./routes/meet";
import { membersRoute } from "./routes/members";
import { roomsRoute } from "./routes/rooms";
import { settingsRoute } from "./routes/settings";
import { storiesRoute } from "./routes/stories";
import { threadsRoute } from "./routes/threads";
import { unreadRoute } from "./routes/unread";
import type { RouteMatch } from "./registry";
import { splitAccountPath } from "@/accounts/account-route";

// Order matters: longer-prefix routes must be tried before their
// shorter prefixes. `channelExtension` (`/r/:c/x/:p/:r`) must beat
// `channel` (`/r/:c`); `groupDmRoom` (`/dm/room/:roomJid`) and
// `dm` (`/dm/:peerJid`) must beat `dmList` (`/dm`).
// `home` (`/` only) sits last and `matchLocation` falls back to it
// for anything that didn't match a real route.
const ORDER = [
  channelExtensionRoute,
  channelRoute,
  groupDmRoomRoute,
  dmRoute,
  dmListRoute,
  feedRoute,
  storiesRoute,
  eventsRoute,
  meetRoute,
  threadsRoute,
  unreadRoute,
  roomsRoute,
  membersRoute,
  settingsRoute,
  adminRoute,
  homeRoute,
] as const;

export function matchLocation(rawPathname: string, searchString: string = ""): RouteMatch {
  // `/a/<accountKey>` names the account, not the page.
  const pathname = splitAccountPath(rawPathname).path;
  for (const route of ORDER) {
    const m = route.tryParse(pathname, searchString);
    if (m) return m;
  }
  return { id: "home" };
}
