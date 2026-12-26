import type { WaddleClient } from "@waddle/xmpp-client-wasm";
import type { PinPermission } from "@/lib/chat-types";
import { waitingRoomLevel, type WaitingRoomLevel } from "@/lib/waiting-room-level";
import { NS_AVATAR_METADATA, spaceImageItemId, type SpaceImageKind } from "./space-images";
import { buildIqXml, type XmlElementSpec } from "./xml-build";

const NS_DATAFORM = "jabber:x:data";
const NS_MUC_OWNER = "http://jabber.org/protocol/muc#owner";
const NS_PUBSUB = "http://jabber.org/protocol/pubsub";
const NS_PUBSUB_OWNER = "http://jabber.org/protocol/pubsub#owner";
const NS_BOOKMARKS_1 = "urn:xmpp:bookmarks:1";
const NS_SPACES_0 = "urn:xmpp:spaces:0";
const NS_MUC_ROOMCONFIG = "http://jabber.org/protocol/muc#roomconfig";
const NS_PUBSUB_NODE_CONFIG = "http://jabber.org/protocol/pubsub#node_config";

type HybridClient = Partial<WaddleClient> & {
  send_raw_iq?: (xml: string) => Promise<string>;
  /** `BrowserXmppClient` sends no raw IQ: pass its `agent`. */
  agent?: never;
};

export const FIELD_PIN_PERMISSION = "{urn:waddle:roomconfig}pinpermission";
/** Who waits before entering the room's calls (`server/docs/specs/waiting-room-level.md`). */
export const FIELD_WAITING_ROOM = "{urn:waddle:roomconfig}waitingroom";
/**
 * Read-only field of a meeting room's metadata form: `1` once the room is
 * archived, closed to new activity (`urn:waddle:meeting:0`). No form sets it.
 */
export const FIELD_ARCHIVED = "{urn:waddle:roomconfig}archived";
const FIELD_ROOM_NAME = "muc#roomconfig_roomname";
const FIELD_ROOM_DESC = "muc#roomconfig_roomdesc";
const FIELD_PUBLIC_ROOM = "muc#roomconfig_publicroom";
const FIELD_MEMBERS_ONLY = "muc#roomconfig_membersonly";
const FIELD_PASSWORD_PROTECTED = "muc#roomconfig_passwordprotectedroom";
const FIELD_ROOM_SECRET = "muc#roomconfig_roomsecret";

/** Who may find and enter a room: the standard muc#owner access fields. */
interface MucRoomAccessParams {
  /** `muc#roomconfig_publicroom`: listed in discovery. */
  isPublic?: boolean;
  /** `muc#roomconfig_membersonly`: only members may enter. */
  membersOnly?: boolean;
  /** Entry password (`muc#roomconfig_roomsecret`). Blank is ignored. */
  password?: string;
}

/** The owner form's current access settings; `null` where it offers none. */
export interface MucRoomAccessSettings {
  isPublic: boolean | null;
  membersOnly: boolean | null;
  /** The secret itself is never returned, only whether one is set. */
  passwordProtected: boolean | null;
  /** Absent where the form does not offer the level. */
  waitingRoom?: WaitingRoomLevel;
  description?: string;
}

function boolField(value: string | undefined): boolean | null {
  if (value === undefined) return null;
  return value === "1" || value.toLowerCase() === "true";
}

function accessFields(access: MucRoomAccessParams): Array<{ name: string; value: string }> {
  const fields: Array<{ name: string; value: string }> = [];
  if (access.isPublic !== undefined) fields.push(dataField(FIELD_PUBLIC_ROOM, access.isPublic ? "1" : "0"));
  if (access.membersOnly !== undefined) fields.push(dataField(FIELD_MEMBERS_ONLY, access.membersOnly ? "1" : "0"));
  const password = access.password?.trim() ? access.password : "";
  if (password) {
    fields.push(dataField(FIELD_PASSWORD_PROTECTED, "1"), dataField(FIELD_ROOM_SECRET, password));
  }
  return fields;
}

interface CreateMucRoomParams extends MucRoomAccessParams {
  roomLocalpart: string;
  nick: string;
  name: string;
  description?: string;
  mucType?: "text" | "forum";
}

interface ConfigureMucRoomParams extends MucRoomAccessParams {
  name: string;
  description?: string;
  /** Remove the entry password (`muc#roomconfig_passwordprotectedroom` off). */
  removePassword?: boolean;
  /** #415: per-room pin permission. */
  pinPermission?: PinPermission;
  /** Only for a room whose owner form offers the level. */
  waitingRoom?: WaitingRoomLevel;
}
interface CreateSpaceNodeParams { nodeId?: string; name: string; description?: string; }
interface PublishMucToSpaceParams { name: string; autojoin?: boolean; }
interface CreateMucInSpaceParams extends CreateMucRoomParams { spaceNode: string; }
interface CreateSpaceWithMucParams {
  spaceNodeId?: string;
  spaceName: string;
  spaceDescription?: string;
  roomLocalpart: string;
  nick: string;
  mucName: string;
  mucDescription?: string;
  mucType?: "text" | "forum";
  isPublic?: boolean;
  membersOnly?: boolean;
  password?: string;
}

function dataField(name: string, value: string) {
  return { name, value };
}

/** XEP-0004 `submit` form carrying each field with one value. */
function submitForm(fields: ReadonlyArray<{ name: string; value: string }>): XmlElementSpec {
  return {
    name: "x",
    ns: NS_DATAFORM,
    attrs: { type: "submit" },
    children: fields.map((field) => ({
      name: "field",
      attrs: { var: field.name },
      children: [{ name: "value", text: field.value }],
    })),
  };
}

function slugifyNodeId(value: string): string {
  return value.trim().toLowerCase().replace(/[^a-z0-9_-]+/g, "-").replace(/^-+|-+$/g, "") || "space";
}

/** Build the IQ with the DOM, so `to` and every payload value are escaped. */
async function sendIq(client: HybridClient, type: "get" | "set", payload: XmlElementSpec, to: string): Promise<string> {
  if (!client.send_raw_iq) throw new Error("XMPP session is not ready");
  return client.send_raw_iq(buildIqXml({ type, id: crypto.randomUUID(), to, payload }));
}

async function joinRoom(client: HybridClient, roomJid: string, nick: string): Promise<void> {
  // #1255: `join_room` itself always requests `<history maxstanzas='0'/>`
  // (XEP-0045 §7.2.15) — MAM catch-up is the authoritative history source.
  if (!client.join_room) throw new Error("XMPP session is not ready");
  await client.join_room(roomJid, nick);
}

async function leaveRoom(client: HybridClient, roomJid: string, nick: string): Promise<void> {
  if (!client.leave_room) throw new Error("XMPP session is not ready");
  return client.leave_room(roomJid, nick);
}

async function fetchMucOwnerConfig(
  client: HybridClient,
  roomJid: string,
): Promise<Map<string, string>> {
  const responseXml = await sendIq(client, "get", { name: "query", ns: NS_MUC_OWNER }, roomJid);
  const doc = new DOMParser().parseFromString(responseXml, "text/xml");
  const form = doc.getElementsByTagNameNS(NS_DATAFORM, "x")[0];
  const fields = new Map<string, string>();
  if (!form) return fields;
  for (const field of Array.from(form.children)) {
    if (field.localName !== "field" || field.namespaceURI !== NS_DATAFORM) continue;
    const name = field.getAttribute("var");
    if (!name) continue;
    // Read the field's own <value> direct child, not <option><value>.
    // list-single fields contain both a current <value> and several
    // <option> elements that each carry their own <value>.
    const valueChild = Array.from(field.children).find(
      (child) => child.localName === "value" && child.namespaceURI === NS_DATAFORM,
    );
    fields.set(name, valueChild?.textContent ?? "");
  }
  return fields;
}

/** The room's current access settings, read from its owner form. Owner-only. */
export async function fetchMucRoomAccess(client: HybridClient, roomJid: string): Promise<MucRoomAccessSettings> {
  const form = await fetchMucOwnerConfig(client, roomJid);
  return {
    isPublic: boolField(form.get(FIELD_PUBLIC_ROOM)),
    membersOnly: boolField(form.get(FIELD_MEMBERS_ONLY)),
    passwordProtected: boolField(form.get(FIELD_PASSWORD_PROTECTED)),
    waitingRoom: waitingRoomLevel(form.get(FIELD_WAITING_ROOM)),
    description: form.get(FIELD_ROOM_DESC),
  };
}

/** #415: XEP-0045 §10.2 owner-config GET-then-SET. Owner-only.
 *
 * Fetches the current room config form, applies the caller's
 * overrides on top, and submits the merged form. This is the
 * conformant pattern: fields the caller does NOT supply round-trip
 * through unchanged so the server doesn't revert un-echoed fields
 * to defaults. */
export async function configureMucRoom(
  client: HybridClient,
  roomJid: string,
  params: ConfigureMucRoomParams,
): Promise<void> {
  const current = await fetchMucOwnerConfig(client, roomJid);
  current.set(FIELD_ROOM_NAME, params.name);
  if (params.description !== undefined) current.set(FIELD_ROOM_DESC, params.description);
  if (params.pinPermission) current.set(FIELD_PIN_PERMISSION, params.pinPermission);
  // Left out, the server keeps the level; echoed, it could undo another owner's change.
  if (params.waitingRoom) current.set(FIELD_WAITING_ROOM, params.waitingRoom);
  else current.delete(FIELD_WAITING_ROOM);
  for (const field of accessFields(params)) current.set(field.name, field.value);
  if (params.removePassword && !params.password?.trim()) {
    current.set(FIELD_PASSWORD_PROTECTED, "0");
    current.delete(FIELD_ROOM_SECRET);
  }
  current.set("FORM_TYPE", NS_MUC_ROOMCONFIG);
  const fields = Array.from(current.entries()).map(([name, value]) => dataField(name, value));
  await sendIq(client, "set", { name: "query", ns: NS_MUC_OWNER, children: [submitForm(fields)] }, roomJid);
}

/** Destroy a room (XEP-0045 §10.9). Owner-only; the room removes every occupant. */
export async function destroyMucRoom(client: HybridClient, roomJid: string): Promise<void> {
  await sendIq(client, "set", { name: "query", ns: NS_MUC_OWNER, children: [{ name: "destroy" }] }, roomJid);
}

export async function createMucRoom(client: HybridClient, mucServiceJid: string, params: CreateMucRoomParams): Promise<{ roomJid: string }> {
  const roomJid = `${params.roomLocalpart}@${mucServiceJid}`;
  await joinRoom(client, roomJid, params.nick);
  const fields = [
    dataField("FORM_TYPE", NS_MUC_ROOMCONFIG),
    dataField("muc#roomconfig_roomname", params.name),
    ...(params.description ? [dataField("muc#roomconfig_roomdesc", params.description)] : []),
    ...(params.mucType === "forum" ? [dataField("{urn:waddle:roomconfig}forum", "1")] : []),
    ...accessFields(params),
  ];
  await sendIq(client, "set", { name: "query", ns: NS_MUC_OWNER, children: [submitForm(fields)] }, roomJid);
  try { await leaveRoom(client, roomJid, params.nick); } catch {}
  return { roomJid };
}

export async function createSpaceNode(client: HybridClient, spacesServiceJid: string, params: CreateSpaceNodeParams): Promise<{ node: string; serviceJid: string }> {
  const nodeId = params.nodeId ?? slugifyNodeId(params.name);
  const fields = [
    dataField("FORM_TYPE", NS_PUBSUB_NODE_CONFIG),
    dataField("pubsub#type", NS_SPACES_0),
    dataField("pubsub#title", params.name),
    dataField("pubsub#access_model", "open"),
    ...(params.description ? [dataField("pubsub#description", params.description)] : []),
  ];
  await sendIq(client, "set", {
    name: "pubsub",
    ns: NS_PUBSUB,
    children: [
      { name: "create", attrs: { node: nodeId } },
      { name: "configure", attrs: { node: nodeId }, children: [submitForm(fields)] },
    ],
  }, spacesServiceJid);
  return { node: nodeId, serviceJid: spacesServiceJid };
}

/**
 * Change a Space's name or description (XEP-0060 §8.2 owner configure).
 * Only the fields given are submitted, so the node's other options stay
 * as they are. Owner-only.
 */
export async function configureSpaceNode(
  client: HybridClient,
  spacesServiceJid: string,
  spaceNode: string,
  changes: { title?: string; description?: string },
): Promise<void> {
  const fields = [
    dataField("FORM_TYPE", NS_PUBSUB_NODE_CONFIG),
    ...(changes.title !== undefined ? [dataField("pubsub#title", changes.title)] : []),
    ...(changes.description !== undefined ? [dataField("pubsub#description", changes.description)] : []),
  ];
  await sendIq(client, "set", {
    name: "pubsub",
    ns: NS_PUBSUB_OWNER,
    children: [{ name: "configure", attrs: { node: spaceNode }, children: [submitForm(fields)] }],
  }, spacesServiceJid);
}

/** Delete a Space (XEP-0060 §8.4 owner delete). Owner-only. */
export async function deleteSpaceNode(client: HybridClient, spacesServiceJid: string, spaceNode: string): Promise<void> {
  await sendIq(client, "set", {
    name: "pubsub",
    ns: NS_PUBSUB_OWNER,
    children: [{ name: "delete", attrs: { node: spaceNode } }],
  }, spacesServiceJid);
}

/** The image a Space's avatar or banner item names (XEP-0503 0.3.0, XEP-0084 `<info/>`). */
interface SpaceImageInfo {
  url: string;
  /** `image/*` content type. */
  type: string;
  bytes: number;
  /** Hex SHA-1 of the image, XEP-0084's item and image id. */
  id: string;
  width?: number;
  height?: number;
}

/** Publish a Space's avatar or banner. Only the Space's owner may; the server refuses anyone else. */
export async function publishSpaceImage(
  client: HybridClient,
  spacesServiceJid: string,
  spaceNode: string,
  kind: SpaceImageKind,
  image: SpaceImageInfo,
): Promise<void> {
  await sendIq(client, "set", {
    name: "pubsub",
    ns: NS_PUBSUB,
    children: [{
      name: "publish",
      attrs: { node: spaceNode },
      children: [{
        name: "item",
        attrs: { id: spaceImageItemId(kind) },
        children: [{
          name: "metadata",
          ns: NS_AVATAR_METADATA,
          children: [{
            name: "info",
            attrs: {
              bytes: String(image.bytes),
              id: image.id,
              type: image.type,
              url: image.url,
              ...(image.width ? { width: String(image.width) } : {}),
              ...(image.height ? { height: String(image.height) } : {}),
            },
          }],
        }],
      }],
    }],
  }, spacesServiceJid);
}

/** Remove a Space's avatar or banner: XEP-0503 removes an image by retracting its item. */
export async function retractSpaceImage(
  client: HybridClient,
  spacesServiceJid: string,
  spaceNode: string,
  kind: SpaceImageKind,
): Promise<void> {
  await sendIq(client, "set", {
    name: "pubsub",
    ns: NS_PUBSUB,
    children: [{
      name: "retract",
      attrs: { node: spaceNode },
      children: [{ name: "item", attrs: { id: spaceImageItemId(kind) } }],
    }],
  }, spacesServiceJid);
}

async function publishMucToSpace(client: HybridClient, spacesServiceJid: string, spaceNode: string, mucJid: string, params: PublishMucToSpaceParams): Promise<void> {
  await sendIq(client, "set", {
    name: "pubsub",
    ns: NS_PUBSUB,
    children: [{
      name: "publish",
      attrs: { node: spaceNode },
      children: [{
        name: "item",
        attrs: { id: mucJid },
        children: [{
          name: "conference",
          ns: NS_BOOKMARKS_1,
          attrs: { name: params.name, autojoin: params.autojoin === false ? "false" : "true" },
        }],
      }],
    }],
  }, spacesServiceJid);
}

/**
 * List a room on another server in a Space (a link). The item carries the
 * room's name only: a link joins nobody, and the server keeps nothing else.
 */
export async function publishSpaceLink(client: HybridClient, spacesServiceJid: string, spaceNode: string, roomJid: string, name: string): Promise<void> {
  await sendIq(client, "set", {
    name: "pubsub",
    ns: NS_PUBSUB,
    children: [{
      name: "publish",
      attrs: { node: spaceNode },
      children: [{ name: "item", attrs: { id: roomJid }, children: [{ name: "conference", ns: NS_BOOKMARKS_1, attrs: { name } }] }],
    }],
  }, spacesServiceJid);
}

/** Take a linked room out of a Space; members' own bookmarks are theirs. */
export async function retractSpaceLink(client: HybridClient, spacesServiceJid: string, spaceNode: string, roomJid: string): Promise<void> {
  await sendIq(client, "set", {
    name: "pubsub",
    ns: NS_PUBSUB,
    children: [{ name: "retract", attrs: { node: spaceNode }, children: [{ name: "item", attrs: { id: roomJid } }] }],
  }, spacesServiceJid);
}

/**
 * Move a MUC bookmark to a different XEP-0503 Space.
 *
 * Implemented as a publish to the target Space — the server-side
 * `handle_spaces_publish` enforces XEP-0503 single-membership by
 * retracting the same `item-id` from every other Space first, so
 * the client doesn't have to issue a separate retract.
 */
export async function moveMucToSpace(
  client: HybridClient,
  spacesServiceJid: string,
  targetSpaceNode: string,
  mucJid: string,
  params: PublishMucToSpaceParams,
): Promise<void> {
  await publishMucToSpace(client, spacesServiceJid, targetSpaceNode, mucJid, params);
}

export async function createMucInSpace(client: HybridClient, mucServiceJid: string, spacesServiceJid: string, params: CreateMucInSpaceParams): Promise<{ roomJid: string; spaceNode: string; spacesServiceJid: string }> {
  const { roomJid } = await createMucRoom(client, mucServiceJid, params);
  await publishMucToSpace(client, spacesServiceJid, params.spaceNode, roomJid, { name: params.name, autojoin: true });
  return { roomJid, spaceNode: params.spaceNode, spacesServiceJid };
}

export async function createSpaceWithMuc(client: HybridClient, mucServiceJid: string, spacesServiceJid: string, params: CreateSpaceWithMucParams): Promise<{ roomJid: string; spaceNode: string; spacesServiceJid: string }> {
  const { node: spaceNode } = await createSpaceNode(client, spacesServiceJid, { nodeId: params.spaceNodeId, name: params.spaceName, description: params.spaceDescription });
  const { roomJid } = await createMucRoom(client, mucServiceJid, { roomLocalpart: params.roomLocalpart, nick: params.nick, name: params.mucName, description: params.mucDescription, mucType: params.mucType, isPublic: params.isPublic, membersOnly: params.membersOnly, password: params.password });
  await publishMucToSpace(client, spacesServiceJid, spaceNode, roomJid, { name: params.mucName, autojoin: true });
  return { roomJid, spaceNode, spacesServiceJid };
}
