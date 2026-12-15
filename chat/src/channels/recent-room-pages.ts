import { sessionRoomPage } from "@/accounts/registry-store";
import type { WaddleSession } from "@/lib/server-auth";
import type { BrowserXmppClient } from "@/lib/xmpp-client";
import { TIMELINE_PAGE_SIZE } from "@/lib/xmpp/mam";

type RoomPage = Awaited<ReturnType<BrowserXmppClient["queryMamPage"]>>;
const encoder = new TextEncoder();

// Derive a separate non-exportable key for this account and session.
// Authenticate the room and format too. Never persist decrypted file bytes.
async function pageKey(account: string, credential: string) {
  const material = await crypto.subtle.importKey("raw", encoder.encode(credential), "HKDF", false, ["deriveKey"]);
  return crypto.subtle.deriveKey({
    name: "HKDF", hash: "SHA-256", salt: encoder.encode(account), info: encoder.encode("waddle.room-page.v1"),
  }, material, { name: "AES-GCM", length: 256 }, false, ["encrypt", "decrypt"]);
}

export async function readRoomPage(session: WaddleSession, room: string): Promise<RoomPage | undefined> {
  const { account_key: account, session_id: credential } = session;
  if (!account || !credential) return;
  try {
    const sealed = await sessionRoomPage(account, credential, room);
    if (!sealed) return;
    const bytes = await crypto.subtle.decrypt(
      { name: "AES-GCM", iv: sealed.iv, additionalData: encoder.encode(room) },
      await pageKey(account, credential), sealed.ciphertext,
    );
    const page: RoomPage = JSON.parse(new TextDecoder().decode(bytes));
    if (page.lastArchiveId && page.messages.length <= TIMELINE_PAGE_SIZE) return page;
  } catch {
    // A corrupt entry or unavailable IndexedDB is a cache miss.
  }
}

export async function writeRoomPage(session: WaddleSession, room: string, page: RoomPage | null) {
  const { account_key: account, session_id: credential } = session;
  if (!account || !credential) return;
  try {
    const bytes = page && encoder.encode(JSON.stringify(page));
    if (!bytes || bytes.byteLength > 128 * 1024) {
      await sessionRoomPage(account, credential, room, null);
      return;
    }
    const iv = crypto.getRandomValues(new Uint8Array(12));
    const ciphertext = await crypto.subtle.encrypt(
      { name: "AES-GCM", iv, additionalData: encoder.encode(room) }, await pageKey(account, credential), bytes,
    );
    await sessionRoomPage(account, credential, room, { iv, ciphertext });
  } catch {
    // The in-memory page remains usable when storage is disabled or full.
  }
}
