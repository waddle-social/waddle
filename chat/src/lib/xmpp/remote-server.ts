// Browsing a whole server: the services a domain lists, the public Spaces
// on its Spaces service, the rooms each Space lists, and the public rooms
// of its MUC service that no Space holds.
//
// Everything is asked of the remote domain itself through the home
// server's federation router (XEP-0030 disco on the domain, then on each
// service it lists; XEP-0060 reads of a Space). The host decides what a
// remote asker may see, so a room or Space it does not list is not offered
// here. Listing a room admits nobody: each join is decided by the room.

import { canonicalDomain, canonicalRoomJid, roomHostDomain, serverDomainForHost } from "./remote-address";
import {
  discoInfoRequest,
  discoItemsRequest,
  describeCommunityAddress,
  fetchSpaceContent,
  hasIdentity,
  NS_BOOKMARKS,
  NS_DISCO_ITEMS,
  NS_MUC,
  NS_PUBSUB,
  NS_SPACES,
  parseDiscoInfo,
  remoteIq,
  type DiscoInfo,
} from "./remote-community";
import { childElements, firstElementNS, parseXmlResponse, type RawIqClient } from "./xml-stanza";
import type { WasmPubsubEvent } from "./wasm-types";

/** Spaces read at the same time, so a server with many does not get a burst. */
const SPACE_READ_CONCURRENCY = 4;

/** Most Spaces and rooms one listing holds. */
const MAX_LISTED = 256;

export interface RemoteServerServices {
  domain: string;
  mucService: string | null;
  spacesService: string | null;
}

export interface RemoteServerRoom {
  roomJid: string;
  name: string | null;
  /**
   * Hosted on the browsed server itself. A Space may list a room on another
   * server; that is the Space publisher's claim, so it is shown but never
   * joined on the user's behalf in bulk.
   */
  hosted: boolean;
}

interface RemoteServerSpace {
  serviceJid: string;
  node: string;
  title: string | null;
  description: string | null;
  /** `null` when the Space's rooms could not be read. */
  rooms: RemoteServerRoom[] | null;
}

export interface RemoteServerListing extends RemoteServerServices {
  spaces: RemoteServerSpace[];
  /** Public rooms of the MUC service that no listed Space holds. */
  looseRooms: RemoteServerRoom[];
}

function isServiceJid(jid: string): boolean {
  return !!jid && !jid.includes("@") && !jid.includes("/");
}

/**
 * Pick the MUC and Spaces services from what a domain's items answered
 * about themselves. A service advertising the Spaces namespace wins; then a
 * PubSub service named `spaces.…`; then any PubSub service.
 */
export function chooseServices(
  domain: string,
  answers: ReadonlyArray<{ jid: string; info: DiscoInfo }>,
): RemoteServerServices {
  const muc = answers.find(({ info }) => hasIdentity(info, "conference") || info.features.has(NS_MUC));
  const pubsub = answers.filter(({ info }) => hasIdentity(info, "pubsub") || info.features.has(NS_PUBSUB));
  const rank = ({ jid, info }: { jid: string; info: DiscoInfo }) =>
    info.features.has(NS_SPACES) ? 0 : jid.split(".")[0] === "spaces" ? 1 : 2;
  const spaces = [...pubsub].sort((a, b) => rank(a) - rank(b))[0];
  return { domain, mucService: muc?.jid ?? null, spacesService: spaces?.jid ?? null };
}

async function mapLimited<T, R>(items: readonly T[], limit: number, run: (item: T) => Promise<R>): Promise<R[]> {
  const results: R[] = new Array(items.length);
  let next = 0;
  const workers = Array.from({ length: Math.min(limit, items.length) }, async () => {
    while (next < items.length) {
      const index = next++;
      results[index] = await run(items[index]!);
    }
  });
  await Promise.all(workers);
  return results;
}

/** Resolve a domain's MUC and Spaces services (XEP-0030 disco#items, then disco#info of each). */
export async function discoverServerServices(xmpp: RawIqClient, domainInput: string): Promise<RemoteServerServices> {
  const domain = canonicalDomain(domainInput);
  if (!domain) throw new Error("That is not a server domain.");
  const itemsId = crypto.randomUUID();
  const items = await remoteIq(xmpp, discoItemsRequest(itemsId, domain), itemsId, domain);
  const query = firstElementNS(items, NS_DISCO_ITEMS, "query");
  const jids = query
    ? childElements(query, "item", NS_DISCO_ITEMS)
      .filter((item) => !item.getAttribute("node"))
      .map((item) => canonicalDomain(item.getAttribute("jid") ?? ""))
      .filter((jid): jid is string => !!jid && isServiceJid(jid))
    : [];
  const answers = (await Promise.all([...new Set(jids)].slice(0, 32).map(async (jid) => {
    try {
      const id = crypto.randomUUID();
      return { jid, info: parseDiscoInfo(await remoteIq(xmpp, discoInfoRequest(id, jid), id, jid)) };
    } catch {
      // A component that does not answer is not one of the two services.
      return null;
    }
  }))).filter((answer): answer is { jid: string; info: DiscoInfo } => answer !== null);
  return chooseServices(domain, answers);
}

function roomIsHosted(roomJid: string, domain: string): boolean {
  const host = roomHostDomain(roomJid);
  return !!host && serverDomainForHost(host) === serverDomainForHost(domain);
}

/** The `jid` and `name` of each `disco#items` entry satisfying `keep`. */
function discoItemEntries(
  doc: Document,
  keep: (item: Element) => boolean,
): Array<{ jid: string; node: string | null; name: string | null }> {
  const query = firstElementNS(doc, NS_DISCO_ITEMS, "query");
  if (!query) return [];
  return childElements(query, "item", NS_DISCO_ITEMS)
    .filter(keep)
    .slice(0, MAX_LISTED)
    .map((item) => ({
      jid: item.getAttribute("jid") ?? "",
      node: item.getAttribute("node"),
      name: item.getAttribute("name")?.trim() || null,
    }));
}

/** The public Spaces on a Spaces service, as the host describes each. */
async function listSpaces(
  xmpp: RawIqClient,
  domain: string,
  spacesService: string,
): Promise<RemoteServerSpace[]> {
  const id = crypto.randomUUID();
  const nodes = discoItemEntries(
    await remoteIq(xmpp, discoItemsRequest(id, spacesService), id, spacesService),
    (item) => !!item.getAttribute("node"),
  );
  const spaces = await mapLimited(nodes, SPACE_READ_CONCURRENCY, async (entry): Promise<RemoteServerSpace | null> => {
    const node = entry.node!;
    try {
      const description = await describeCommunityAddress(xmpp, { kind: "space", serviceJid: spacesService, node });
      // Nodes that are not Spaces are not offered.
      if (description.kind !== "space") return null;
      let rooms: RemoteServerRoom[] | null = null;
      try {
        const content = await fetchSpaceContent(xmpp, spacesService, node);
        rooms = content.rooms.map((room) => ({
          roomJid: room.roomJid,
          name: room.name,
          hosted: roomIsHosted(room.roomJid, domain),
        }));
      } catch {
        rooms = null;
      }
      return {
        serviceJid: spacesService,
        node,
        title: description.title ?? entry.name,
        description: description.description,
        rooms,
      };
    } catch {
      return null;
    }
  });
  return spaces.filter((space): space is RemoteServerSpace => space !== null);
}

/** The rooms a MUC service lists (XEP-0045 §6.3). */
async function listMucRooms(xmpp: RawIqClient, domain: string, mucService: string): Promise<RemoteServerRoom[]> {
  const id = crypto.randomUUID();
  const doc = await remoteIq(xmpp, discoItemsRequest(id, mucService), id, mucService);
  const rooms: RemoteServerRoom[] = [];
  for (const entry of discoItemEntries(doc, (item) => !item.getAttribute("node") && (item.getAttribute("jid") ?? "").includes("@"))) {
    const roomJid = canonicalRoomJid(entry.jid);
    if (roomJid) rooms.push({ roomJid, name: entry.name, hosted: roomIsHosted(roomJid, domain) });
  }
  return rooms;
}

/**
 * Everything a user can add from a server: its Spaces with their rooms, and
 * the MUC service's public rooms that are in no Space. A server without a
 * Spaces (or MUC) service lists none of that kind; one with neither says so
 * by returning an empty listing, which the caller reports.
 */
export async function browseServer(xmpp: RawIqClient, domainInput: string): Promise<RemoteServerListing> {
  const services = await discoverServerServices(xmpp, domainInput);
  const spaces = services.spacesService
    ? await listSpaces(xmpp, services.domain, services.spacesService)
    : [];
  let looseRooms: RemoteServerRoom[] = [];
  if (services.mucService) {
    const inSpace = new Set(spaces.flatMap((space) => (space.rooms ?? []).map((room) => room.roomJid)));
    looseRooms = (await listMucRooms(xmpp, services.domain, services.mucService))
      .filter((room) => !inSpace.has(room.roomJid));
  }
  return { ...services, spaces, looseRooms };
}

/** A room change a followed Space published (XEP-0060 §7.1 item and retract notifications). */
export interface SpaceRoomChange {
  serviceJid: string;
  node: string;
  upserts: Array<{ roomJid: string; name: string | null }>;
  retracts: string[];
}

/**
 * Read a PubSub notification as a change to a Space's rooms. Items other
 * than room bookmarks (images, anything else) and malformed ones are
 * ignored. `null` when the event names no sender or holds no room change.
 */
export function spaceRoomChange(event: WasmPubsubEvent): SpaceRoomChange | null {
  const serviceJid = event.from ? canonicalDomain(event.from.split("/")[0] ?? "") : null;
  if (!serviceJid || !event.node) return null;
  const change: SpaceRoomChange = { serviceJid, node: event.node, upserts: [], retracts: [] };
  for (const item of event.items) {
    const roomJid = item.id ? canonicalRoomJid(item.id) : null;
    if (!roomJid) continue;
    if (item.retracted) {
      change.retracts.push(roomJid);
      continue;
    }
    if (item.payload.kind !== "opaque") continue;
    const name = conferenceName(item.payload.xml);
    if (name === undefined) continue;
    change.upserts.push({ roomJid, name });
  }
  return change.upserts.length > 0 || change.retracts.length > 0 ? change : null;
}

/** The `name` of an item's `<conference/>`; `undefined` when it holds none. */
function conferenceName(xml: string): string | null | undefined {
  try {
    const doc = parseXmlResponse(xml);
    const conference = firstElementNS(doc, NS_BOOKMARKS, "conference");
    if (!conference) return undefined;
    return conference.getAttribute("name")?.trim() || null;
  } catch {
    return undefined;
  }
}
