import { effectScope, nextTick } from "vue";
import { toaster } from "../src/ui/toaster";
import { useUpdateNotice } from "../src/shell/update-notice";
import { afterEach, beforeEach, describe, expect, mock, test } from "bun:test";
import { $callState } from "../src/lib/calls/call-store";
import { startMucCallAction } from "../src/lib/calls/muc-call-actions";
import { failedChunks, loadAppChunk } from "../src/lib/app-chunk";
import { useServiceWorkerUpdate } from "../src/shell/service-worker-update";

class FakeServiceWorker extends EventTarget {
	state: ServiceWorkerState;
	postMessage = mock((_message: unknown) => {});

	constructor(state: ServiceWorkerState) {
		super();
		this.state = state;
	}
}

class FakeServiceWorkerRegistration extends EventTarget {
	active: ServiceWorker | null = null;
	installing: ServiceWorker | null = null;
	waiting: ServiceWorker | null = null;
	update = mock(async () => {});
}

class FakeServiceWorkerContainer extends EventTarget {
	controller: ServiceWorker | null = null;
	registration: ServiceWorkerRegistration | null = null;
	getRegistration = mock(async () => this.registration);
	register = mock(async () => this.registration);
}

const originalWindow = globalThis.window;
const originalDocument = globalThis.document;
const originalNavigator = globalThis.navigator;
const originalDateNow = Date.now;

let serviceWorker: FakeServiceWorkerContainer;
let reload: ReturnType<typeof mock>;
let setIntervalMock: ReturnType<typeof mock>;
let clearIntervalMock: ReturnType<typeof mock>;
let now = 1_000_000;
let nextIntervalId = 0;
const intervalCallbacks = new Map<number, () => void>();

async function flushPromises() {
	await Promise.resolve();
	await Promise.resolve();
	await new Promise((resolve) => setTimeout(resolve, 0));
}

function advanceTime(ms: number) {
	now += ms;
}

function runScheduledUpdateCheck() {
	const callback = intervalCallbacks.values().next().value;
	callback?.();
}

beforeEach(() => {
	// Bun shares the lazy-load state with earlier suites. An old failed
	// import would activate manual refresh before this worker is ready.
	failedChunks.value = new Set();
	serviceWorker = new FakeServiceWorkerContainer();
	serviceWorker.controller = new FakeServiceWorker(
		"activated",
	) as unknown as ServiceWorker;
	reload = mock(() => {});
	now = 1_000_000;
	nextIntervalId = 0;
	intervalCallbacks.clear();
	setIntervalMock = mock((callback: TimerHandler) => {
		const id = ++nextIntervalId;
		intervalCallbacks.set(id, callback as () => void);
		return id;
	});
	clearIntervalMock = mock((id: number) => {
		intervalCallbacks.delete(id);
	});
	Date.now = () => now;

	const windowMock = Object.assign(new EventTarget(), {
		setInterval: setIntervalMock,
		clearInterval: clearIntervalMock,
		location: {
			reload,
		},
	});

	const documentMock = Object.assign(new EventTarget(), {
		visibilityState: "visible" as DocumentVisibilityState,
	});

	Object.defineProperty(globalThis, "window", {
		configurable: true,
		writable: true,
		value: windowMock,
	});
	Object.defineProperty(globalThis, "document", {
		configurable: true,
		writable: true,
		value: documentMock,
	});
	Object.defineProperty(globalThis, "navigator", {
		configurable: true,
		writable: true,
		value: {
			serviceWorker,
		},
	});
});

afterEach(() => {
	$callState.set({ phase: "idle" });
	useServiceWorkerUpdate().stop();
	Date.now = originalDateNow;

	if (originalWindow === undefined) {
		Reflect.deleteProperty(globalThis, "window");
	} else {
		Object.defineProperty(globalThis, "window", {
			configurable: true,
			writable: true,
			value: originalWindow,
		});
	}

	if (originalDocument === undefined) {
		Reflect.deleteProperty(globalThis, "document");
	} else {
		Object.defineProperty(globalThis, "document", {
			configurable: true,
			writable: true,
			value: originalDocument,
		});
	}

	if (originalNavigator === undefined) {
		Reflect.deleteProperty(globalThis, "navigator");
	} else {
		Object.defineProperty(globalThis, "navigator", {
			configurable: true,
			writable: true,
			value: originalNavigator,
		});
	}
});

describe("useServiceWorkerUpdate activation flow", () => {
	test("tracks an installing worker until it becomes a waiting refresh", async () => {
		const appUpdate = useServiceWorkerUpdate();
		const registration = new FakeServiceWorkerRegistration();
		const installingWorker = new FakeServiceWorker("installing");
		serviceWorker.registration =
			registration as unknown as ServiceWorkerRegistration;

		await appUpdate.start();

		registration.installing = installingWorker as unknown as ServiceWorker;
		registration.dispatchEvent(new Event("updatefound"));

		expect(appUpdate.installingState.value).toBe("installing");
		expect(appUpdate.updateAvailable.value).toBe(false);

		registration.installing = null;
		registration.waiting = installingWorker as unknown as ServiceWorker;
		installingWorker.state = "installed";
		installingWorker.dispatchEvent(new Event("statechange"));
		await flushPromises();

		expect(appUpdate.installingState.value).toBe("installed");
		expect(appUpdate.updateAvailable.value).toBe(true);
		expect(appUpdate.canApplyUpdate.value).toBe(true);
	});

	test("checks for updates again on focus and polling, then cleans up listeners", async () => {
		const appUpdate = useServiceWorkerUpdate();
		const registration = new FakeServiceWorkerRegistration();
		serviceWorker.registration =
			registration as unknown as ServiceWorkerRegistration;

		await appUpdate.start();

		expect(registration.update).toHaveBeenCalledTimes(1);
		expect(appUpdate.lastCheckedAt.value).toBe(now);
		expect(setIntervalMock).toHaveBeenCalledTimes(1);
		expect(intervalCallbacks.size).toBe(1);

		window.dispatchEvent(new Event("focus"));
		await flushPromises();
		expect(registration.update).toHaveBeenCalledTimes(1);

		advanceTime(61_000);
		window.dispatchEvent(new Event("focus"));
		await flushPromises();
		expect(registration.update).toHaveBeenCalledTimes(2);

		advanceTime(61_000);
		runScheduledUpdateCheck();
		await flushPromises();
		expect(registration.update).toHaveBeenCalledTimes(3);

		appUpdate.stop();
		expect(clearIntervalMock).toHaveBeenCalledTimes(1);
		expect(intervalCallbacks.size).toBe(0);
	});

	test("deduplicates repeat apply requests while activation is pending", async () => {
		const appUpdate = useServiceWorkerUpdate();
		const waitingWorker = new FakeServiceWorker("installed");
		const registration = new FakeServiceWorkerRegistration();
		registration.waiting = waitingWorker as unknown as ServiceWorker;
		serviceWorker.registration =
			registration as unknown as ServiceWorkerRegistration;

		await appUpdate.start();

		expect(appUpdate.updateAvailable.value).toBe(true);
		expect(await appUpdate.applyUpdate()).toBe(true);
		expect(await appUpdate.applyUpdate()).toBe(true);
		expect(waitingWorker.postMessage).toHaveBeenCalledTimes(1);
		expect(waitingWorker.postMessage).toHaveBeenCalledWith({
			type: "SKIP_WAITING",
		});
		expect(appUpdate.canApplyUpdate.value).toBe(false);
		expect(appUpdate.isApplyingUpdate.value).toBe(true);
	});

	test("reloads the current tab after controllerchange and treats repeat clicks as safe", async () => {
		const appUpdate = useServiceWorkerUpdate();
		const waitingWorker = new FakeServiceWorker("installed");
		const activeWorker = new FakeServiceWorker("activated");
		const registration = new FakeServiceWorkerRegistration();
		registration.waiting = waitingWorker as unknown as ServiceWorker;
		serviceWorker.registration =
			registration as unknown as ServiceWorkerRegistration;

		expect(await appUpdate.applyUpdate()).toBe(true);
		expect(reload).not.toHaveBeenCalled();

		registration.waiting = null;
		registration.active = activeWorker as unknown as ServiceWorker;
		serviceWorker.controller = activeWorker as unknown as ServiceWorker;
		serviceWorker.dispatchEvent(new Event("controllerchange"));

		expect(reload).toHaveBeenCalledTimes(1);
		expect(appUpdate.controllerChanged.value).toBe(true);
		expect(appUpdate.isApplyingUpdate.value).toBe(false);
		expect(await appUpdate.applyUpdate()).toBe(true);
	});

	test("triggers an update check when the document becomes visible after the throttle window", async () => {
		const appUpdate = useServiceWorkerUpdate();
		const registration = new FakeServiceWorkerRegistration();
		serviceWorker.registration =
			registration as unknown as ServiceWorkerRegistration;

		await appUpdate.start();
		expect(registration.update).toHaveBeenCalledTimes(1);

		// Simulate hidden→visible: visibilityState is still "visible" here, throttle blocks it
		document.dispatchEvent(new Event("visibilitychange"));
		await flushPromises();
		expect(registration.update).toHaveBeenCalledTimes(1);

		// After the throttle window, a visible transition should trigger a check
		advanceTime(61_000);
		Object.defineProperty(document, "visibilityState", {
			configurable: true,
			writable: true,
			value: "hidden",
		});
		document.dispatchEvent(new Event("visibilitychange"));
		await flushPromises();
		expect(registration.update).toHaveBeenCalledTimes(1);

		Object.defineProperty(document, "visibilityState", {
			configurable: true,
			writable: true,
			value: "visible",
		});
		document.dispatchEvent(new Event("visibilitychange"));
		await flushPromises();
		expect(registration.update).toHaveBeenCalledTimes(2);
	});

	test("does not trigger an update check when the document becomes hidden", async () => {
		const appUpdate = useServiceWorkerUpdate();
		const registration = new FakeServiceWorkerRegistration();
		serviceWorker.registration =
			registration as unknown as ServiceWorkerRegistration;

		await appUpdate.start();
		expect(registration.update).toHaveBeenCalledTimes(1);

		advanceTime(61_000);
		Object.defineProperty(document, "visibilityState", {
			configurable: true,
			writable: true,
			value: "hidden",
		});
		document.dispatchEvent(new Event("visibilitychange"));
		await flushPromises();

		expect(registration.update).toHaveBeenCalledTimes(1);
	});

	test("concurrent checkForUpdate calls share a single inflight update() call", async () => {
		const appUpdate = useServiceWorkerUpdate();
		const registration = new FakeServiceWorkerRegistration();
		serviceWorker.registration =
			registration as unknown as ServiceWorkerRegistration;

		await appUpdate.start();
		advanceTime(61_000);

		const p1 = appUpdate.checkForUpdate();
		const p2 = appUpdate.checkForUpdate();

		const [r1, r2] = await Promise.all([p1, p2]);
		// Both callers share the same pending check: one update() call, same resolved value
		expect(r1).toBe(r2);
		expect(registration.update).toHaveBeenCalledTimes(2);
	});

	test("stop() while a check is inflight abandons the result via lifecycle token", async () => {
		const appUpdate = useServiceWorkerUpdate();
		const registration = new FakeServiceWorkerRegistration();
		serviceWorker.registration =
			registration as unknown as ServiceWorkerRegistration;

		await appUpdate.start();
		advanceTime(61_000);

		const p = appUpdate.checkForUpdate();
		appUpdate.stop();

		const result = await p;
		expect(result).toBeNull();
		expect(appUpdate.isChecking.value).toBe(false);
		expect(appUpdate.hasWaitingWorker.value).toBe(false);
	});

	test("does not reload when another source changes the controller", async () => {
		const appUpdate = useServiceWorkerUpdate();
		const registration = new FakeServiceWorkerRegistration();
		serviceWorker.registration =
			registration as unknown as ServiceWorkerRegistration;

		await appUpdate.start();
		serviceWorker.dispatchEvent(new Event("controllerchange"));

		expect(reload).not.toHaveBeenCalled();
		expect(appUpdate.controllerChanged.value).toBe(true);
	});

	test("resets applying state when skip-waiting fails", async () => {
		const appUpdate = useServiceWorkerUpdate();
		const waitingWorker = new FakeServiceWorker("installed");
		waitingWorker.postMessage = mock(() => {
			throw new Error("boom");
		});
		const registration = new FakeServiceWorkerRegistration();
		registration.waiting = waitingWorker as unknown as ServiceWorker;
		serviceWorker.registration =
			registration as unknown as ServiceWorkerRegistration;

		expect(await appUpdate.applyUpdate()).toBe(false);
		expect(waitingWorker.postMessage).toHaveBeenCalledTimes(1);
		expect(appUpdate.isApplyingUpdate.value).toBe(false);
		expect(appUpdate.canApplyUpdate.value).toBe(true);
	});
});

const media = { audio: true, video: false };
const outgoing = { phase: "outgoing", sid: "call", to: "bob@example.test", media } as const;

async function pendingUpdate() {
	const app = useServiceWorkerUpdate();
	const worker = new FakeServiceWorker("installed");
	const registration = new FakeServiceWorkerRegistration();
	registration.waiting = worker as unknown as ServiceWorker;
	serviceWorker.registration = registration as unknown as ServiceWorkerRegistration;
	await app.start();
	return { app, worker, registration };
}

test("refresh waits for call setup to end before activating the worker", async () => {
	const { app, worker } = await pendingUpdate();
	$callState.set(outgoing);
	expect(app.canApplyUpdate.value).toBe(false);
	expect(await app.applyUpdate()).toBe(false);
	expect(worker.postMessage).not.toHaveBeenCalled();
	$callState.set({ phase: "ended", sid: "call", reason: null });
	expect(app.canApplyUpdate.value).toBe(true);
	expect(await app.applyUpdate()).toBe(true);
});

test("joining the room for a call already blocks refresh", async () => {
	const { app, worker } = await pendingUpdate();
	const join = Promise.withResolvers<void>();
	const starting = startMucCallAction({
		roomJid: "room@muc.example.test", media, isBusy: () => false, setStarting: () => {},
		getSender: () => ({} as never), getSelfNick: () => "alice", ensureJoined: () => join.promise,
	});
	try {
		expect(await app.applyUpdate()).toBe(false);
		expect(worker.postMessage).not.toHaveBeenCalled();
	} finally {
		join.reject(new Error("room unavailable"));
		await starting;
	}
	expect(app.canApplyUpdate.value).toBe(true);
});

test("if a call starts during activation, only a fresh click after the call reloads", async () => {
	const { app, registration } = await pendingUpdate();
	await app.applyUpdate();
	registration.waiting = null;
	$callState.set({ phase: "active", kind: "dm", peer: outgoing.to, sid: outgoing.sid, media,
		join: { room: "test", url: "wss://calls.example.test", token: "stub", identity: "alice" } });
	serviceWorker.dispatchEvent(new Event("controllerchange"));
	expect(reload).not.toHaveBeenCalled();
	expect(app.canApplyUpdate.value).toBe(false);
	$callState.set({ phase: "idle" });
	expect(reload).not.toHaveBeenCalled();
	expect(app.canApplyUpdate.value).toBe(true);
	expect(await app.applyUpdate()).toBe(true);
	expect(reload).toHaveBeenCalledTimes(1);
});

test("a stale import offers a manual refresh before registration, never mid-call", async () => {
	const app = useServiceWorkerUpdate();
	await loadAppChunk("wasm", async () => { throw new TypeError("Failed to fetch dynamically imported module"); }).catch(() => {});
	try {
		expect(app.updateAvailable.value).toBe(true);
		expect(reload).not.toHaveBeenCalled();
		$callState.set(outgoing);
		expect(await app.applyUpdate()).toBe(false);
		expect(reload).not.toHaveBeenCalled();
		$callState.set({ phase: "idle" });
		expect(await app.applyUpdate()).toBe(true);
		expect(reload).toHaveBeenCalledTimes(1);
	} finally {
		await loadAppChunk("wasm", async () => "restored");
	}
});

test("a dismissible update waits until after the call and leaves Refresh available in settings", async () => {
	const scope = effectScope();
	try {
		$callState.set(outgoing);
		const { app, worker } = await pendingUpdate();
		scope.run(useUpdateNotice);
		await nextTick();
		expect(toaster.getVisibleToasts()).toHaveLength(0);
		$callState.set({ phase: "idle" });
		await nextTick();
		const [notice] = toaster.getVisibleToasts();
		expect(notice?.title).toBe("Update ready");
		expect(notice?.action?.label).toBe("Refresh");
		toaster.remove(notice!.id);
		expect(app.canApplyUpdate.value).toBe(true);
		expect(await app.applyUpdate()).toBe(true);
		expect(worker.postMessage).toHaveBeenCalledTimes(1);
	} finally {
		scope.stop();
		toaster.remove();
	}
});

test("another failed sign-in lookup can offer recovery again after dismissal", async () => {
	const scope = effectScope();
	try {
		scope.run(useUpdateNotice);
		for (let attempt = 0; attempt < 2; attempt++) {
			await loadAppChunk("wasm", async () => { throw new TypeError("missing chunk"); }).catch(() => {});
			await nextTick();
			const [notice] = toaster.getVisibleToasts();
			expect(notice?.action?.label).toBe("Refresh");
			toaster.remove(notice!.id);
		}
	} finally {
		await loadAppChunk("wasm", async () => "restored");
		scope.stop();
		toaster.remove();
	}
});
