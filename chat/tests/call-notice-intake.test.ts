import { afterEach, describe, expect, test } from "bun:test";
import { BrowserXmppClient, type LiveDmMessage } from "../src/lib/xmpp-client";
import type { WaddleSession } from "../src/lib/server-auth";
import type { WasmMessage } from "../src/lib/xmpp/wasm-types";
import { nullResumePersistence } from "../src/lib/xmpp/resume-persistence";
import { $callState, $lastCallError, clearCallState, tearDownActiveCall } from "../src/lib/calls/call-store";
import { useCallEngine } from "../src/lib/calls/use-call-engine";
import { DisconnectReason } from "./helpers/connected-livekit";
import { MUTED_BY_MODERATOR_CODE } from "../src/lib/calls/call-notice";
import type { CallState, LiveKitJoin } from "../src/lib/calls/types";
import { toaster } from "../src/ui/toaster";
import { createStorageMock, installMockBrowserGlobals } from "./helpers/mock-browser-storage";

installMockBrowserGlobals({
	beforeEachExtra: () => {
		toaster.remove();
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
	if (call?.phase === "active") {
		$callState.set({ ...call, join: { ...call.join, identity: client.fullJid } });
	} else if (call) $callState.set(call);
	else clearCallState();
	try {
		deliverInboundMessage(client, makeMuteNoticeMessage(overrides(client.fullJid)));
		return { dms, roomMessages, toasts: toaster.getVisibleToasts() };
	} finally {
		await client.disconnect();
	}
}

describe("administrative call endings", () => {
	function directEnd(to: string, initiator = "alice@example.com", sid = "dm-sid-1"): Partial<WasmMessage> {
		return {
			to,
			from: "example.com",
			body: "The tenant owner ended this call.",
			call_notice: {
				code: "call-ended-by-owner",
				values: [{ name: "initiator", value: initiator }, { name: "sid", value: sid }],
			},
		};
	}

	test("a room-wide owner notice explains the end without creating a timeline message", async () => {
		const { dms, roomMessages, toasts } = await deliver(activeRoomCall, (to) => ({
			to,
			message_type: "groupchat",
			is_muc: true,
			body: "The tenant owner ended this call.",
			call_notice: { code: "call-ended-by-owner", values: [] },
		}));

		expect(toasts.map((item) => item.title)).toEqual(["The tenant owner ended this call."]);
		expect(dms).toHaveLength(0);
		expect(roomMessages).toHaveLength(0);
	});

	test("the initiating tenant explains an operator-ended 1:1 call without creating a DM", async () => {
		const call: CallState = {
			...activeDmCall,
			peer: "alice@another.example/phone",
			join: { ...join, room: "alice@another.example::dm-sid-1" },
		};
		const { dms, toasts } = await deliver(call, (to) => ({
			to,
			from: "another.example",
			body: "A deployment operator ended this call.",
			call_notice: {
				code: "call-ended-by-operator",
				values: [
					{ name: "initiator", value: "alice@another.example" },
					{ name: "sid", value: "dm-sid-1" },
				],
			},
		}));

		expect(toasts.map((item) => item.title)).toEqual(["A deployment operator ended this call."]);
		expect(dms).toHaveLength(0);
	});

	test("a voluntary hangup does not claim a later room-wide notice", async () => {
		const client = new BrowserXmppClient(session, nullResumePersistence);
		try {
			$callState.set({ ...activeRoomCall, join: { ...join, identity: client.fullJid } });
			await tearDownActiveCall(null, "success");
			deliverInboundMessage(client, makeMuteNoticeMessage({
				to: client.fullJid,
				message_type: "groupchat",
				is_muc: true,
				call_notice: { code: "call-ended-by-operator", values: [] },
			}));
			expect(toaster.getVisibleToasts()).toHaveLength(0);
		} finally {
			await client.disconnect();
		}
	});

	test.each(["notice first", "disconnect first"] as const)("room closure has one explanation (%s)", async (order) => {
		const client = new BrowserXmppClient(session, nullResumePersistence);
		const engine = useCallEngine().engine as unknown as {
			emit: (event: string, detail: unknown) => void;
		};
		const notice = makeMuteNoticeMessage({
			to: client.fullJid,
			message_type: "groupchat",
			is_muc: true,
			call_notice: { code: "call-ended-by-owner", values: [] },
		});
		const now = Date.now;
		try {
			$callState.set({ ...activeRoomCall, join: { ...join, identity: client.fullJid } });
			if (order === "notice first") deliverInboundMessage(client, notice);
			engine.emit("disconnected", { origin: "transport", reason: DisconnectReason.ROOM_DELETED });
			if (order === "disconnect first") {
				expect($lastCallError.get()).toBe("The call room was closed.");
				// A terminal room sweep can run well after the SFU disconnect.
				Date.now = () => now() + 30_000;
				deliverInboundMessage(client, notice);
			}
			expect($lastCallError.get()).toBeNull();
			expect(toaster.getVisibleToasts().map((item) => item.title)).toEqual(["The tenant owner ended this call."]);
		} finally {
			Date.now = now;
			await client.disconnect();
		}
	});

	test("a Jingle termination can precede the direct explanation", async () => {
		const { dms, toasts } = await deliver(activeDmCall, (to) => {
			$callState.set({ phase: "ended", sid: activeDmCall.sid, reason: "success" });
			return directEnd(to);
		});
		expect(toasts.map((item) => item.title)).toEqual(["The tenant owner ended this call."]);
		expect(dms).toHaveLength(0);
	});

	test("explicit logout forgets the previous call even when the XMPP resource is reused", async () => {
		const client = new BrowserXmppClient(session, nullResumePersistence);
		$callState.set({ ...activeDmCall, join: { ...activeDmCall.join, identity: client.fullJid } });
		await client.disconnect();
		deliverInboundMessage(client, makeMuteNoticeMessage(directEnd(client.fullJid)));
		expect(toaster.getVisibleToasts()).toHaveLength(0);
	});

	test("a room notice never explains a call in another room", async () => {
		const { toasts } = await deliver(activeRoomCall, (to) => ({
			to,
			from: "other@muc.example.com",
			message_type: "groupchat",
			is_muc: true,
			call_notice: { code: "call-ended-by-owner", values: [] },
		}));
		expect(toasts).toHaveLength(0);
	});

	const ignored: [string, NoticeOverrides][] = [
		["another tenant", (to) => ({ ...directEnd(to), from: "another.example" })],
		["another initiator", (to) => directEnd(to, "mallory@example.com")],
		["another session", (to) => directEnd(to, "alice@example.com", "other")],
		["another resource", () => directEnd("bob@example.com/phone")],
		["a carbon", (to) => ({ ...directEnd(to), carbon: { sent: false, received: true } })],
	];
	test.each(ignored)("ignores %s without creating a phantom DM", async (_, overrides) => {
		const { dms, toasts } = await deliver(activeDmCall, overrides);
		expect(toasts).toHaveLength(0);
		expect(dms).toHaveLength(0);
	});

	test("a person cannot send a call-end notice or hide their message with its payload", async () => {
		const { dms, toasts } = await deliver(activeDmCall, (to) => ({
			...directEnd(to),
			from: "alice@example.com/phone",
			message_type: "chat",
			body: "hello",
		}));
		expect(toasts).toHaveLength(0);
		expect(dms.map((message) => message.body)).toEqual(["hello"]);
	});
});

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

test("personal removal explains the call ending without creating a DM", async () => {
	const result = await deliver(activeRoomCall, (to) => ({
		to, body: "Alice removed you from this call.",
		call_notice: { code: "removed-by-moderator", values: [{ name: "actor", value: "Alice" }] },
	}));
	expect(result.dms).toHaveLength(0);
	expect(result.toasts.map(t => t.title)).toEqual(["Alice removed you from this call."]);
});

test("a removal for another device cannot explain this call ending", async () => {
	const result = await deliver(activeRoomCall, () => ({
		to: "bob@example.com/another", body: "Removed",
		call_notice: { code: "removed-by-moderator", values: [] },
	}));
	expect(result.toasts).toHaveLength(0);
	expect(result.dms).toHaveLength(0);
});

test("a person cannot hide a normal message with a removal payload", async () => {
	const result = await deliver(activeRoomCall, (to) => ({
		from: "alice@example.com", to, body: "hello",
		call_notice: { code: "removed-by-moderator", values: [] },
	}));
	expect(result.toasts).toHaveLength(0);
	expect(result.dms).toHaveLength(1);
});

test("a personal call-lock notice creates no conversation or duplicate of the IQ refusal", async () => {
	const result = await deliver(null, (to) => ({
		to, body: "A moderator locked this call.",
		call_notice: { code: "call-locked", values: [{ name: "sid", value: "old-attempt" }] },
	}));
	expect(result.dms).toHaveLength(0);
	expect(result.roomMessages).toHaveLength(0);
	expect(result.toasts).toHaveLength(0);
});
