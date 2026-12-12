import { afterEach, describe, expect, test } from "bun:test";
import { BrowserXmppClient, type LiveDmMessage } from "../src/lib/xmpp-client";
import type { WaddleSession } from "../src/lib/server-auth";
import type { WasmMessage } from "../src/lib/xmpp/wasm-types";
import { nullResumePersistence } from "../src/lib/xmpp/resume-persistence";
import { $callState, clearCallState } from "../src/lib/calls/call-store";
import { MUTED_BY_MODERATOR_CODE } from "../src/lib/calls/call-notice";
import type { CallState, LiveKitJoin } from "../src/lib/calls/types";
import { toaster } from "../src/ui/toaster";
import { createStorageMock, installMockBrowserGlobals } from "./helpers/mock-browser-storage";

installMockBrowserGlobals({
	beforeEachExtra: () => {
		Object.defineProperty(window, "sessionStorage", {
			value: createStorageMock(),
			configurable: true,
		});
	},
});

const session: WaddleSession = {
	username: "bob",
	jid: "bob@example.com",
	session_id: "test-session",
	xmpp_websocket_url: "wss://example.com/ws",
};

const join: LiveKitJoin = {
	url: "wss://livekit.test",
	room: "room@muc.example.com",
	identity: "bob@example.com/web",
	token: "jwt",
};

const activeRoomCall: CallState = {
	phase: "active",
	kind: "muc",
	peer: "room@muc.example.com",
	sid: "muc-sid-1",
	media: { audio: true, video: false },
	join,
};

function deliverInboundMessage(client: BrowserXmppClient, message: WasmMessage): void {
	(client as unknown as { handleMessage(msg: WasmMessage): void }).handleMessage(message);
}

function makeMuteNoticeMessage(overrides: Partial<WasmMessage> = {}): WasmMessage {
	return {
		id: `notice-${crypto.randomUUID()}`,
		from: "room@muc.example.com",
		to: "bob@example.com/web",
		body: "Alice muted your microphone.",
		message_type: "normal",
		is_muc: false,
		reaction_emojis: [],
		markup_spans: [],
		mention_uris: [],
		references: [],
		shared_files: [],
		link_previews: [],
		is_sticker: false,
		call_notice: {
			code: MUTED_BY_MODERATOR_CODE,
			values: [{ name: "actor", value: "Alice" }],
		},
		...overrides,
	};
}

afterEach(() => {
	clearCallState();
	toaster.remove();
});

const activeDmCall: CallState = {
	phase: "active",
	kind: "dm",
	peer: "alice@example.com/phone",
	sid: "dm-sid-1",
	media: { audio: true, video: false },
	join: { ...join, room: "alice@example.com::dm-sid-1" },
};

type NoticeOverrides = (fullJid: string) => Partial<WasmMessage>;

// Deliver one inbound message during `call` and report what it produced.
async function deliver(call: CallState | null, overrides: NoticeOverrides) {
	const client = new BrowserXmppClient(session, nullResumePersistence);
	const dms: LiveDmMessage[] = [];
	const roomMessages: unknown[] = [];
	client.setDirectMessageHandler((dm) => dms.push(dm));
	client.setMessageHandler((msg) => roomMessages.push(msg));
	if (call) $callState.set(call);
	else clearCallState();
	try {
		deliverInboundMessage(client, makeMuteNoticeMessage(overrides(client.fullJid)));
		return { dms, roomMessages, toasts: toaster.getVisibleToasts() };
	} finally {
		await client.disconnect();
	}
}

describe("muted-by-moderator call notice intake", () => {
	test("matching notice shows transient toast and creates no DM or room message", async () => {
		const { dms, roomMessages, toasts } = await deliver(activeRoomCall, (to) => ({ to }));

		expect(
			toasts.some(
				(item) => item.title === "Alice muted your microphone. Unmute when you're ready.",
			),
		).toBe(true);
		expect(dms).toHaveLength(0);
		expect(roomMessages).toHaveLength(0);
	});

	const ignored: [string, CallState | null, NoticeOverrides][] = [
		["for a different room", activeRoomCall, (to) => ({ from: "other-room@muc.example.com", to })],
		[
			"addressed to a different resource",
			activeRoomCall,
			() => ({ to: `${session.jid}/some-other-resource` }),
		],
		["when there is no active call", null, (to) => ({ to })],
		[
			"from the bare room during a 1:1 call",
			activeDmCall,
			(to) => ({ from: "room@muc.example.com", to }),
		],
	];
	test.each(ignored)("ignores a notice %s and creates no DM", async (_, call, overrides) => {
		const { dms, roomMessages, toasts } = await deliver(call, overrides);

		expect(toasts).toHaveLength(0);
		expect(dms).toHaveLength(0);
		expect(roomMessages).toHaveLength(0);
	});

	const passedThrough: [string, string][] = [
		["a person's full JID", "mallory@example.com/phone"],
		["a person's bare JID", "mallory@example.com"],
		["a room occupant", "room@muc.example.com/Alice"],
	];
	test.each(passedThrough)(
		"keeps a chat from %s that carries the notice element as a DM",
		async (_, from) => {
			const { dms, toasts } = await deliver(activeRoomCall, (to) => ({
				from,
				to,
				body: `hello from ${from}`,
				message_type: "chat",
			}));

			expect(toasts).toHaveLength(0);
			expect(dms).toHaveLength(1);
			expect(dms[0]?.body).toBe(`hello from ${from}`);
		},
	);
});
