import { applicationCondition } from "@/lib/xmpp/stanza-error-context";
import { barePeerJid } from "@/lib/xmpp/jid";
import { requireRawIq } from "@/lib/xmpp/extension-commands/transport";
import type { XmppSendIq } from "@/lib/xmpp/extension-commands/types";
import { escapeXml, readXmlAttr } from "@/lib/xmpp/extension-commands/xml";

/**
 * The wire of a room call's waiting room, as somebody held by it uses it
 * (`server/docs/specs/call-admission.md`).
 */
const NS_CALL_ADMISSION = "urn:waddle:call-admission:0";

export type KnockState =
  | { status: "waiting"; expiresAt: number }
  | { status: "admitted" | "denied" | "expired" | "none" };

/** Whether `error` refuses a call join that a knock can open. */
export function knockRequired(error: unknown): boolean {
  const condition = applicationCondition(error);
  return condition?.namespace === NS_CALL_ADMISSION && condition.name === "knock-required";
}

function admissionIq(type: "get" | "set", room: string, payload: "knock" | "withdraw"): string {
  return `<iq type="${type}" id="${crypto.randomUUID()}" to="${escapeXml(barePeerJid(room))}">`
    + `<${payload} xmlns="${NS_CALL_ADMISSION}"/></iq>`;
}

function parseKnockState(xml: string): KnockState {
  const attrs = /<knock\b([^>]*)>/.exec(xml)?.[1] ?? "";
  const status = readXmlAttr(attrs, "status");
  switch (status) {
    case "waiting": {
      const expiresAt = Date.parse(readXmlAttr(attrs, "expires") ?? "");
      if (Number.isNaN(expiresAt)) break;
      return { status, expiresAt };
    }
    case "admitted":
    case "denied":
    case "expired":
    case "none":
      return { status };
  }
  throw new Error("The room gave no readable answer to the knock.");
}

/** Ask to be let in. While already waiting, the wait moves to this device. */
export async function knock(xmpp: XmppSendIq, room: string): Promise<KnockState> {
  return parseKnockState(await requireRawIq(xmpp)(admissionIq("set", room, "knock")));
}

/** Where our knock stands, without knocking. */
export async function readKnock(xmpp: XmppSendIq, room: string): Promise<KnockState> {
  return parseKnockState(await requireRawIq(xmpp)(admissionIq("get", room, "knock")));
}

export async function withdrawKnock(xmpp: XmppSendIq, room: string): Promise<void> {
  await requireRawIq(xmpp)(admissionIq("set", room, "withdraw"));
}
