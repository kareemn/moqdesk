import * as Moq from "@moq/net";
import { aad, Cipher } from "./e2e.ts";
import { codeToHid } from "./hid.ts";
import {
	Button,
	CLIPBOARD_TRACK,
	CURSOR_TRACK,
	decodeClipboard,
	decodeCursor,
	encodeInput,
	INPUT_TRACK,
	type InputEvent,
	MAX_CLIPBOARD_BYTES,
	splitHangFrame,
	VIDEO_TRACK,
	VIEWER_PREFIX,
} from "./proto.ts";

interface Target {
	url: URL;
	name: string;
	optInKey: string;
	cipher?: Cipher;
	fingerprint?: Uint8Array;
	viewOnly: boolean;
	clipboard: boolean;
}

const canvas = document.getElementById("screen") as HTMLCanvasElement;
const ctx = canvas.getContext("2d", { alpha: false })!;
const statusEl = document.getElementById("status")!;
const statsEl = document.getElementById("stats")!;
const clipboardBtn = document.getElementById("clipboard-toggle") as HTMLButtonElement;
const form = document.getElementById("connect") as HTMLFormElement;
const stage = document.getElementById("stage")!;
const remoteCursor = document.createElement("img");
remoteCursor.id = "remote-cursor";
remoteCursor.hidden = true;
stage.appendChild(remoteCursor);

const setStatus = (s: string) => {
	statusEl.textContent = s;
};

function hexBytes(hex: string): Uint8Array {
	if (!/^([0-9a-fA-F]{2})+$/.test(hex)) throw new Error("bad fingerprint");
	return Uint8Array.from(hex.match(/../g)!.map((h) => parseInt(h, 16)));
}

const CLIPBOARD_OPT_IN_KEY = "moqdesk_clipboard_opt_in";

async function targetOptInKey(url: URL, name: string, fingerprintHex: string, key: string): Promise<string> {
	const data = new TextEncoder().encode(JSON.stringify([url.href, name, fingerprintHex.toLowerCase(), key]));
	const digest = new Uint8Array(await crypto.subtle.digest("SHA-256", data));
	return Array.from(digest, (b) => b.toString(16).padStart(2, "0")).join("");
}

function hasClipboardOptIn(optInKey: string): boolean {
	if (!optInKey) return false;
	try {
		return sessionStorage.getItem(CLIPBOARD_OPT_IN_KEY) === optInKey;
	} catch {
		return false;
	}
}

function setClipboardOptIn(optInKey: string, enabled: boolean) {
	try {
		if (enabled && optInKey) sessionStorage.setItem(CLIPBOARD_OPT_IN_KEY, optInKey);
		else sessionStorage.removeItem(CLIPBOARD_OPT_IN_KEY);
	} catch {
		// Ignore storage restrictions; the header toggle remains available after connect.
	}
}

async function parseTarget(fragment: string): Promise<Target | undefined> {
	const p = new URLSearchParams(fragment.replace(/^#/, ""));
	const viewOnly = p.get("view") === "1";
	const key = p.get("key");
	const cipher = key ? await Cipher.parse(key) : undefined;
	const name = p.get("name") || "desk";
	const relay = p.get("relay");
	// Optional certificate pin for relays with self-signed certificates (e.g. local testing).
	const fp = p.get("fp");
	const pin = fp ? hexBytes(fp) : undefined;
	if (relay) {
		const url = new URL(relay);
		const optInKey = await targetOptInKey(url, name, fp ?? "", key ?? "");
		// Never trust clipboard opt-in from the URL fragment; require an explicit local UI action.
		const clipboard = hasClipboardOptIn(optInKey);
		return { url, name, optInKey, cipher, fingerprint: pin, viewOnly, clipboard };
	}
	// Direct: the host's ticket moqdesk://HOST:PORT/TOKEN#FINGERPRINT.
	const ticket = p.get("ticket");
	if (ticket) {
		const m = /^moqdesk:\/\/([^/]+)\/([^#]+)#([0-9a-fA-F]{64})$/.exec(ticket.trim());
		if (!m) throw new Error("bad ticket");
		const fingerprint = hexBytes(m[3]);
		const url = new URL(`https://${m[1]}/${m[2]}`);
		const optInKey = await targetOptInKey(url, name, m[3], key ?? "");
		const clipboard = hasClipboardOptIn(optInKey);
		return { url, name, optInKey, cipher, fingerprint, viewOnly, clipboard };
	}
	return undefined;
}

function showForm() {
	form.hidden = false;
	setStatus("not connected");
	form.onsubmit = async (e) => {
		e.preventDefault();
		const data = new FormData(form);
		// Accept the shell-quoted ticket exactly as moqdesk-host prints it.
		let link = String(data.get("link") || "").trim();
		if (/^'.*'$/.test(link)) link = link.slice(1, -1).replaceAll("'\\''", "'");
		const fields = (keys: string[], p = new URLSearchParams()) => {
			for (const k of keys) {
				const v = String(data.get(k) || "").trim();
				if (v) p.set(k, v);
			}
			return p.toString();
		};
		let fragment: string;
		// Check tickets first: they contain a `#` before the certificate fingerprint.
		if (link.startsWith("moqdesk://")) fragment = fields(["name", "key"], new URLSearchParams({ ticket: link }));
		else if (link.includes("#")) fragment = link.slice(link.indexOf("#") + 1);
		else fragment = fields(["relay", "name", "key"]);
		const parsed = await parseTarget(fragment).catch(() => undefined);
		setClipboardOptIn(parsed?.optInKey ?? "", data.get("clipboard") === "1");
		location.hash = fragment;
		location.reload();
	};
}

// Map client coordinates to remote pixels, accounting for object-fit: contain letterboxing.
function layout() {
	const r = canvas.getBoundingClientRect();
	const scale = Math.min(r.width / canvas.width, r.height / canvas.height);
	const w = canvas.width * scale;
	const h = canvas.height * scale;
	return { left: r.left + (r.width - w) / 2, top: r.top + (r.height - h) / 2, scale };
}

function toRemote(e: { clientX: number; clientY: number }) {
	const l = layout();
	const x = (e.clientX - l.left) / l.scale;
	const y = (e.clientY - l.top) / l.scale;
	return { x: Math.max(0, Math.min(canvas.width - 1, x)), y: Math.max(0, Math.min(canvas.height - 1, y)) };
}

function codecFromSps(annexb: Uint8Array): string | undefined {
	for (let i = 0; i + 4 < annexb.length; i++) {
		if (annexb[i] === 0 && annexb[i + 1] === 0 && annexb[i + 2] === 1 && (annexb[i + 3] & 0x1f) === 7) {
			const hex = (b: number) => b.toString(16).padStart(2, "0");
			return `avc1.${hex(annexb[i + 4])}${hex(annexb[i + 5])}${hex(annexb[i + 6])}`;
		}
	}
	return undefined;
}

let frames = 0;
setInterval(() => {
	statsEl.textContent = canvas.width > 1 ? `${canvas.width}×${canvas.height} · ${frames} fps` : "";
	frames = 0;
}, 1000);

function makeDecoder() {
	return new VideoDecoder({
		output: (frame) => {
			if (canvas.width !== frame.displayWidth || canvas.height !== frame.displayHeight) {
				canvas.width = frame.displayWidth;
				canvas.height = frame.displayHeight;
			}
			ctx.drawImage(frame, 0, 0);
			frame.close();
			frames++;
		},
		error: (err) => console.warn("decoder error", err),
	});
}

/** Follow the live edge: whenever a newer group (GOP) arrives, abandon the current one. */
async function playVideo(desk: Moq.Broadcast.Consumer, target: Target) {
	const sub = desk.track(VIDEO_TRACK).subscribe({ priority: 1 });
	const trackAad = aad(target.name, VIDEO_TRACK);
	let decoder = makeDecoder();
	let codec: string | undefined;
	let next = sub.recvGroup();
	let current = -1;
	for (;;) {
		const group = await next;
		if (!group) return;
		next = sub.recvGroup();
		if (group.sequence <= current) {
			group.close();
			continue;
		}
		current = group.sequence;
		let first = true;
		for (;;) {
			const res = await Promise.race([
				group.readFrame().then(
					(f) => ({ frame: f }),
					() => ({ frame: undefined }),
				),
				next.then(() => ({ newer: true as const })),
			]);
			if ("newer" in res) break;
			const frame = res.frame;
			if (!frame) break;
			let payload = frame.payload;
			if (target.cipher) {
				try {
					payload = await target.cipher.open(trackAad, payload);
				} catch {
					setStatus("wrong key: can't decrypt video");
					continue;
				}
			}
			const { timestamp, payload: data } = splitHangFrame(payload);
			if (first) {
				const c = codecFromSps(data);
				if (c && (c !== codec || decoder.state !== "configured")) {
					if (decoder.state === "closed") decoder = makeDecoder();
					decoder.configure({ codec: c, optimizeForLatency: true, hardwareAcceleration: "no-preference" });
					codec = c;
				}
				// Drop any backlog so we never fall behind the live edge.
				if (decoder.decodeQueueSize > 2) {
					decoder.reset();
					if (codec) decoder.configure({ codec, optimizeForLatency: true });
				}
			}
			if (decoder.state !== "configured") continue;
			decoder.decode(new EncodedVideoChunk({ type: first ? "key" : "delta", timestamp, data }));
			first = false;
			setStatus(target.viewOnly ? "connected (view only)" : "connected");
		}
		group.close();
	}
}

async function playCursor(desk: Moq.Broadcast.Consumer, target: Target) {
	const sub = desk.track(CURSOR_TRACK).subscribe({ priority: 2 });
	const trackAad = aad(target.name, CURSOR_TRACK);
	let hot = { x: 0, y: 0 };
	let pos = { x: 0, y: 0 };
	const place = () => {
		const l = layout();
		remoteCursor.style.left = `${l.left - stage.getBoundingClientRect().left + (pos.x - hot.x) * l.scale}px`;
		remoteCursor.style.top = `${l.top - stage.getBoundingClientRect().top + (pos.y - hot.y) * l.scale}px`;
		remoteCursor.style.width = `${remoteCursor.naturalWidth * l.scale}px`;
	};
	window.addEventListener("resize", place);
	for (;;) {
		const group = await sub.recvGroup();
		if (!group) return;
		for (;;) {
			const frame = await group.readFrame().catch(() => undefined);
			if (!frame) break;
			let payload = frame.payload;
			if (target.cipher) {
				payload = await target.cipher.open(trackAad, payload).catch(() => new Uint8Array());
				if (!payload.length) continue;
			}
			const update = decodeCursor(payload);
			pos = { x: update.x, y: update.y };
			if (update.type === "Shape") {
				hot = { x: update.hotX, y: update.hotY };
				const img = new ImageData(new Uint8ClampedArray(update.rgba), update.width, update.height);
				const off = new OffscreenCanvas(update.width, update.height);
				off.getContext("2d")!.putImageData(img, 0, 0);
				const url = URL.createObjectURL(await off.convertToBlob());
				// Interactive: the local cursor takes the remote shape, so it never lags the hand.
				if (!target.viewOnly) canvas.style.cursor = `url(${url}) ${hot.x} ${hot.y}, default`;
				const old = remoteCursor.src;
				remoteCursor.src = url;
				await remoteCursor.decode().catch(() => {});
				if (old) URL.revokeObjectURL(old);
			}
			remoteCursor.hidden = !target.viewOnly;
			if (target.viewOnly) place();
		}
	}
}

function startInput(track: Moq.Track.Producer, target: Target, id: string) {
	const trackAad = aad(`${VIEWER_PREFIX}/${target.name}/${id}`, INPUT_TRACK);
	let group: Moq.Group.Producer | undefined;
	let started = 0;
	let counter = 0n;
	let chain = Promise.resolve();
	const send = (ev: InputEvent) => {
		// Encryption is async; chain sends so frames keep their order.
		chain = chain.then(async () => {
			const now = performance.now();
			// Rotate groups so the host's bounded subscription never buffers a long history.
			if (!group || now - started > 1000) {
				group?.close();
				group = track.appendGroup();
				started = now;
			}
			let payload = encodeInput(ev);
			if (target.cipher) payload = await target.cipher.sealInput(trackAad, ++counter, payload);
			group.writeFrame({ payload, timestamp: Moq.Time.Timestamp.now() });
		});
	};

	canvas.tabIndex = 0;
	canvas.focus();
	const buttons: Record<number, number> = { 0: Button.LEFT, 1: Button.MIDDLE, 2: Button.RIGHT, 3: Button.BACK, 4: Button.FORWARD };
	canvas.addEventListener("pointermove", (e) => {
		for (const ev of e.getCoalescedEvents?.().slice(-1) ?? [e]) send({ type: "PointerMove", ...toRemote(ev) });
	});
	canvas.addEventListener("pointerdown", (e) => {
		e.preventDefault();
		canvas.focus();
		canvas.setPointerCapture(e.pointerId);
		send({ type: "PointerMove", ...toRemote(e) });
		if (e.button in buttons) send({ type: "Button", button: buttons[e.button], pressed: true });
	});
	canvas.addEventListener("pointerup", (e) => {
		send({ type: "PointerMove", ...toRemote(e) });
		if (e.button in buttons) send({ type: "Button", button: buttons[e.button], pressed: false });
	});
	canvas.addEventListener("contextmenu", (e) => e.preventDefault());

	const scroll = { x: 0, y: 0 };
	canvas.addEventListener(
		"wheel",
		(e) => {
			e.preventDefault();
			const unit = e.deltaMode === WheelEvent.DOM_DELTA_LINE ? 1 / 3 : e.deltaMode === WheelEvent.DOM_DELTA_PAGE ? 3 : 1 / 100;
			scroll.x += e.deltaX * unit;
			scroll.y += e.deltaY * unit;
			const dx = Math.trunc(scroll.x);
			const dy = Math.trunc(scroll.y);
			if (dx || dy) {
				scroll.x -= dx;
				scroll.y -= dy;
				send({ type: "Scroll", dx, dy });
			}
		},
		{ passive: false },
	);

	// Keep remote modifiers in sync with the browser's view, e.g. when Shift was pressed before focus.
	const held = new Set<number>();
	const modifiers: [string, number, number][] = [
		["Control", 0xe0, 0xe4],
		["Shift", 0xe1, 0xe5],
		["Alt", 0xe2, 0xe6],
		["Meta", 0xe3, 0xe7],
	];
	const syncModifiers = (e: KeyboardEvent) => {
		for (const [name, left, right] of modifiers) {
			const down = e.getModifierState(name);
			if (down && !held.has(left) && !held.has(right)) {
				held.add(left);
				send({ type: "Key", hid: left, pressed: true });
			} else if (!down) {
				for (const hid of [left, right]) {
					if (held.delete(hid)) send({ type: "Key", hid, pressed: false });
				}
			}
		}
	};
	const key = (pressed: boolean) => (e: KeyboardEvent) => {
		const hid = codeToHid(e.code);
		if (hid === undefined) return;
		if (pressed) held.add(hid);
		else held.delete(hid);
		if (hid < 0xe0) syncModifiers(e);
		e.preventDefault();
		// The host's X server generates its own autorepeat.
		if (e.repeat) return;
		send({ type: "Key", hid, pressed });
	};
	canvas.addEventListener("keydown", key(true));
	canvas.addEventListener("keyup", key(false));
	const releaseAll = () => {
		held.clear();
		send({ type: "ReleaseAll" });
	};
	canvas.addEventListener("blur", releaseAll);
	window.addEventListener("blur", releaseAll);
	window.addEventListener("pagehide", releaseAll);
	send({ type: "RequestKeyframe" });
	return send;
}

const utf8Bytes = (s: string) => new TextEncoder().encode(s).length;

async function playClipboard(desk: Moq.Broadcast.Consumer, target: Target, onText: (text: string) => void) {
	const sub = desk.track(CLIPBOARD_TRACK).subscribe({ priority: 3 });
	const trackAad = aad(target.name, CLIPBOARD_TRACK);
	let latest = -1;
	let lastSeq = 0;
	for (;;) {
		const group = await sub.recvGroup();
		if (!group) return;
		if (group.sequence <= latest) {
			group.close();
			continue;
		}
		latest = group.sequence;
		for (;;) {
			const frame = await group.readFrame().catch(() => undefined);
			if (!frame) break;
			let payload = frame.payload;
			if (target.cipher) {
				payload = await target.cipher.open(trackAad, payload).catch(() => new Uint8Array());
				if (!payload.length) continue;
			}
			try {
				const update = decodeClipboard(payload);
				if (update.seq <= lastSeq) continue;
				lastSeq = update.seq;
				onText(update.text);
			} catch (err) {
				console.warn("bad clipboard message", err);
			}
		}
		group.close();
	}
}

function setupClipboard(
	desk: Moq.Broadcast.Consumer,
	target: Target,
	sendInput?: (ev: InputEvent) => void,
) {
	const available = typeof navigator !== "undefined" && Boolean(navigator.clipboard);
	let enabled = target.clipboard && available;
	let subscribed = false;
	let initialized = false;
	let lastSynced: string | undefined;
	let latestRemote: string | undefined;
	let pendingWrite: string | undefined;
	let busy = false;

	clipboardBtn.hidden = false;
	const renderButton = () => {
		if (!available) {
			clipboardBtn.disabled = true;
			clipboardBtn.textContent = "Clipboard: Unavailable";
			clipboardBtn.title = "Async Clipboard API requires HTTPS or localhost";
			clipboardBtn.classList.remove("on");
			return;
		}
		clipboardBtn.textContent = enabled ? "Clipboard: On" : "Clipboard: Off";
		clipboardBtn.classList.toggle("on", enabled);
	};

	const flushPendingWrite = async (): Promise<boolean> => {
		if (!enabled || pendingWrite === undefined || busy) return false;
		busy = true;
		try {
			while (enabled && pendingWrite !== undefined) {
				const text = pendingWrite;
				pendingWrite = undefined;
				try {
					await navigator.clipboard.writeText(text);
					lastSynced = text;
					initialized = true;
				} catch {
					pendingWrite = text;
					return false;
				}
			}
			return true;
		} finally {
			busy = false;
		}
	};

	const onRemoteText = (text: string) => {
		latestRemote = text || undefined;
		if (!text) {
			pendingWrite = undefined;
			return;
		}
		if (!enabled || text === lastSynced) return;
		pendingWrite = text;
		void flushPendingWrite();
	};

	const ensureSubscribed = () => {
		if (!enabled || subscribed) return;
		subscribed = true;
		void playClipboard(desk, target, onRemoteText).catch((err) => {
			console.debug("clipboard track ended", err);
		});
	};

	const syncLocal = async (baselineOnly = false) => {
		if (!enabled || busy || !document.hasFocus()) return;
		if (pendingWrite !== undefined) {
			await flushPendingWrite();
			return;
		}
		if (!sendInput) return;
		busy = true;
		try {
			const text = await navigator.clipboard.readText();
			if (!enabled || pendingWrite !== undefined) return;
			if (!initialized || baselineOnly) {
				initialized = true;
				lastSynced = text;
				return;
			}
			// readText() returns "" for non-text clipboard items (e.g. images); don't erase the host clipboard.
			if (text && text !== lastSynced && utf8Bytes(text) <= MAX_CLIPBOARD_BYTES) {
				lastSynced = text;
				sendInput({ type: "Clipboard", text });
			}
		} catch {
			// Permission denied or unfocused; will retry on next user gesture / focus.
		} finally {
			busy = false;
			if (enabled && pendingWrite !== undefined) void flushPendingWrite();
		}
	};

	clipboardBtn.onclick = () => {
		if (!available) return;
		enabled = !enabled;
		setClipboardOptIn(target.optInKey, enabled);
		renderButton();
		if (enabled) {
			initialized = false;
			ensureSubscribed();
			if (latestRemote !== undefined && latestRemote !== lastSynced) {
				pendingWrite = latestRemote;
				void flushPendingWrite();
			} else {
				void syncLocal(true);
			}
		} else {
			pendingWrite = undefined;
		}
		canvas.focus();
	};

	const onGesture = () => {
		if (!enabled) return;
		void syncLocal();
	};
	window.addEventListener("focus", onGesture);
	canvas.addEventListener("pointerdown", onGesture);
	const timer = window.setInterval(() => {
		if (enabled && document.hasFocus()) void syncLocal();
	}, 500);

	renderButton();
	if (enabled) {
		ensureSubscribed();
		void syncLocal(true);
	}

	return () => {
		enabled = false;
		window.clearInterval(timer);
		window.removeEventListener("focus", onGesture);
		canvas.removeEventListener("pointerdown", onGesture);
		clipboardBtn.onclick = null;
	};
}

async function waitForBroadcast(requesting: Moq.Origin.Requesting): Promise<Moq.Broadcast.Consumer> {
	for (;;) {
		const active = requesting.active.peek();
		if (active) return active;
		await requesting.active.changed();
	}
}

async function run(target: Target) {
	setStatus(`connecting to ${target.url.host}…`);
	const subscribe = new Moq.Origin.Producer();
	const publish = new Moq.Origin.Producer();
	const connection = await Moq.Connection.connect({
		url: target.url,
		consume: subscribe,
		publish: publish.consume(),
		webtransport: target.fingerprint
			? { serverCertificateHashes: [{ algorithm: "sha-256", value: target.fingerprint as BufferSource }] }
			: undefined,
		// The WebSocket fallback can't pin a certificate, so it must not carry a pinned connection's token.
		websocket: target.fingerprint ? { enabled: false } : undefined,
	});
	setStatus(`waiting for desktop "${target.name}"…`);

	let sendInput: ((ev: InputEvent) => void) | undefined;
	if (!target.viewOnly) {
		const id = Array.from(crypto.getRandomValues(new Uint8Array(8)), (b) => b.toString(16).padStart(2, "0")).join("");
		const viewer = publish.createBroadcast(Moq.Path.from(VIEWER_PREFIX, target.name, id));
		const input = viewer.createTrack(INPUT_TRACK, { priority: 255 });
		viewer.announce();
		sendInput = startInput(input, target, id);
	} else {
		canvas.classList.add("view-only");
	}

	const desk = await waitForBroadcast(subscribe.request(Moq.Path.from(target.name)));
	const stopClipboard = setupClipboard(desk, target, sendInput);
	try {
		await Promise.race([playVideo(desk, target), playCursor(desk, target), connection.closed]);
	} finally {
		stopClipboard();
	}
	throw new Error("disconnected");
}

async function main() {
	let target: Target | undefined;
	try {
		target = await parseTarget(location.hash);
	} catch (err) {
		setStatus(String(err));
	}
	if (!target) return showForm();
	if (!("VideoDecoder" in window)) return setStatus("this browser lacks WebCodecs; use Chrome, Edge or Safari 17+");
	for (;;) {
		try {
			await run(target);
		} catch (err) {
			console.warn(err);
			setStatus(`${err instanceof Error ? err.message : err}; reconnecting…`);
		}
		await new Promise((r) => setTimeout(r, 2000));
		location.reload();
	}
}

void main();
