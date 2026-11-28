import * as Moq from "@moq/net";
import { aad, Cipher } from "./e2e.ts";
import { codeToHid } from "./hid.ts";
import {
	Button,
	CURSOR_TRACK,
	decodeCursor,
	encodeInput,
	INPUT_TRACK,
	type InputEvent,
	splitHangFrame,
	VIDEO_TRACK,
	VIEWER_PREFIX,
} from "./proto.ts";

interface Target {
	url: URL;
	name: string;
	cipher?: Cipher;
	fingerprint?: Uint8Array;
	viewOnly: boolean;
	direct: boolean;
}

class ConnectionError extends Error {}

const LITE_UNROUTABLE = 0x36;
const INVALID_TICKET = "Invalid ticket. Expected moqdesk://HOST:PORT/TOKEN#<64-hex fingerprint>.";
const canvas = document.getElementById("screen") as HTMLCanvasElement;
const ctx = canvas.getContext("2d", { alpha: false })!;
const statusEl = document.getElementById("status")!;
const statsEl = document.getElementById("stats")!;
const form = document.getElementById("connect") as HTMLFormElement;
const editConnection = document.getElementById("edit-connection") as HTMLButtonElement;
const stage = document.getElementById("stage")!;
const remoteCursor = document.createElement("img");
remoteCursor.id = "remote-cursor";
remoteCursor.hidden = true;
stage.appendChild(remoteCursor);

const setStatus = (s: string) => {
	if (statusEl.textContent !== s) statusEl.textContent = s;
};

function hexBytes(hex: string): Uint8Array {
	return Uint8Array.from(hex.match(/../g)!.map((h) => parseInt(h, 16)));
}

function parseUrl(value: string): URL | undefined {
	try {
		return new URL(value);
	} catch {
		return undefined;
	}
}

async function parseTarget(p: URLSearchParams): Promise<Target | undefined> {
	const relay = p.get("relay");
	const ticket = p.get("ticket");
	if (relay === null && ticket === null) return undefined;
	const viewOnly = p.get("view") === "1";
	const key = p.get("key");
	const cipher = key ? await Cipher.parse(key).catch(() => {
		throw new Error("Invalid key. Copy the end-to-end key from the host’s viewer link.");
	}) : undefined;
	const name = p.get("name") || "desk";
	if (relay !== null) {
		const url = parseUrl(relay);
		if (!url) throw new Error("Invalid relay URL. Copy the full relay URL from the host’s viewer link.");
		// Optional certificate pin for relays with self-signed certificates (e.g. local testing).
		const fp = p.get("fp");
		if (fp && !/^[0-9a-fA-F]{64}$/.test(fp)) throw new Error("Invalid relay fingerprint. Copy the viewer link again.");
		return { url, name, cipher, fingerprint: fp ? hexBytes(fp) : undefined, viewOnly, direct: false };
	}
	// Direct: the host's ticket moqdesk://HOST:PORT/TOKEN#FINGERPRINT.
	const m = /^moqdesk:\/\/([^/]+)\/([^#]+)#([0-9a-fA-F]{64})$/.exec(ticket?.trim() ?? "");
	if (!m) throw new Error(INVALID_TICKET);
	const url = parseUrl(`https://${m[1]}/${m[2]}`);
	if (!url || url.username || url.password) throw new Error(INVALID_TICKET);
	return { url, name, cipher, fingerprint: hexBytes(m[3]), viewOnly, direct: true };
}

function showForm(p: URLSearchParams) {
	if (!form.hidden) return;
	form.hidden = false;
	const initialLink = p.get("ticket") ?? "";
	const initialRelay = p.get("relay") ?? "";
	for (const [field, value] of [
		["link", initialLink],
		["relay", initialRelay],
		["name", p.get("name") || "desk"],
		["key", p.get("key") ?? ""],
	]) {
		(form.elements.namedItem(field) as HTMLInputElement).value = value;
	}
	form.onsubmit = (e) => {
		e.preventDefault();
		const data = new FormData(form);
		const relay = String(data.get("relay") || "").trim();
		let link = String(data.get("link") || "").trim();
		if (link === initialLink.trim() && relay && relay !== initialRelay.trim()) link = "";
		// Accept the shell-quoted ticket exactly as moqdesk-host prints it.
		if (/^'.*'$/.test(link)) link = link.slice(1, -1).replaceAll("'\\''", "'");
		let fragment = new URLSearchParams();
		if (/^(https?:\/\/[^#]*)?#/i.test(link)) {
			fragment = new URLSearchParams(link.slice(link.indexOf("#") + 1));
		} else {
			if (link) fragment.set("ticket", link);
			else if (relay) fragment.set("relay", relay);
			if (fragment.has("ticket") || fragment.has("relay")) {
				for (const field of ["name", "key"]) {
					const value = String(data.get(field) || "").trim();
					if (value) fragment.set(field, value);
				}
				if (p.get("view") === "1") fragment.set("view", "1");
				const fp = p.get("fp");
				if (!link && fp && relay === p.get("relay")) fragment.set("fp", fp);
			}
		}
		location.hash = fragment.toString();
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

function startInput(track: Moq.Track.Producer, target: Target, id: string, signal: AbortSignal) {
	const trackAad = aad(`${VIEWER_PREFIX}/${target.name}/${id}`, INPUT_TRACK);
	let group: Moq.Group.Producer | undefined;
	let started = 0;
	let counter = 0n;
	let chain = Promise.resolve();
	const send = (ev: InputEvent) => {
		// Encryption is async; chain sends so frames keep their order.
		chain = chain.then(async () => {
			if (signal.aborted) return;
			const now = performance.now();
			// Rotate groups so the host's bounded subscription never buffers a long history.
			if (!group || now - started > 1000) {
				group?.close();
				group = track.appendGroup();
				started = now;
			}
			let payload = encodeInput(ev);
			if (target.cipher) payload = await target.cipher.sealInput(trackAad, ++counter, payload);
			if (!signal.aborted) group.writeFrame({ payload, timestamp: Moq.Time.Timestamp.now() });
		});
	};

	canvas.tabIndex = 0;
	canvas.focus();
	const buttons: Record<number, number> = { 0: Button.LEFT, 1: Button.MIDDLE, 2: Button.RIGHT, 3: Button.BACK, 4: Button.FORWARD };
	canvas.addEventListener("pointermove", (e) => {
		for (const ev of e.getCoalescedEvents?.().slice(-1) ?? [e]) send({ type: "PointerMove", ...toRemote(ev) });
	}, { signal });
	canvas.addEventListener("pointerdown", (e) => {
		e.preventDefault();
		canvas.focus();
		canvas.setPointerCapture(e.pointerId);
		send({ type: "PointerMove", ...toRemote(e) });
		if (e.button in buttons) send({ type: "Button", button: buttons[e.button], pressed: true });
	}, { signal });
	canvas.addEventListener("pointerup", (e) => {
		send({ type: "PointerMove", ...toRemote(e) });
		if (e.button in buttons) send({ type: "Button", button: buttons[e.button], pressed: false });
	}, { signal });
	canvas.addEventListener("contextmenu", (e) => e.preventDefault(), { signal });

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
		{ passive: false, signal },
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
	canvas.addEventListener("keydown", key(true), { signal });
	canvas.addEventListener("keyup", key(false), { signal });
	const releaseAll = () => {
		held.clear();
		send({ type: "ReleaseAll" });
	};
	canvas.addEventListener("blur", releaseAll, { signal });
	window.addEventListener("blur", releaseAll, { signal });
	window.addEventListener("pagehide", releaseAll, { signal });
	send({ type: "RequestKeyframe" });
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
	const inputEvents = new AbortController();
	const requesting = subscribe.request(Moq.Path.from(target.name));
	const disconnected = (err: Error | null) => { throw err ?? new Error("disconnected"); };
	let sessionClosed = false;
	const sessionEnd = connection.closed.then((err) => {
		sessionClosed = true;
		return err;
	});
	const closed = sessionEnd.then(disconnected);
	try {
		if (!target.viewOnly) {
			const id = Array.from(crypto.getRandomValues(new Uint8Array(8)), (b) => b.toString(16).padStart(2, "0")).join("");
			const viewer = publish.createBroadcast(Moq.Path.from(VIEWER_PREFIX, target.name, id));
			const input = viewer.createTrack(INPUT_TRACK, { priority: 255 });
			viewer.announce();
			startInput(input, target, id, inputEvents.signal);
		} else {
			canvas.classList.add("view-only");
		}
		const desk = await Promise.race([waitForBroadcast(requesting), requesting.closed.then(disconnected), closed]);
		await Promise.race([playVideo(desk, target), playCursor(desk, target), closed]);
		throw new Error("disconnected");
	} catch (err) {
		if (
			connection.version.startsWith("moq-lite-") && err instanceof Moq.Error.Stream &&
			(err.code === LITE_UNROUTABLE || err.code === Moq.StreamCode.NotFound)
		) {
			throw new ConnectionError(`Desktop "${target.name}" is not available. Check the desktop name and make sure it is being shared.`, { cause: err });
		}
		// The media stream can abort before WebTransport reports the session's close code.
		const reason = await Promise.race([sessionEnd, new Promise<void>((resolve) => setTimeout(resolve, 100))]);
		throw reason ?? err;
	} finally {
		inputEvents.abort();
		requesting.close();
		if (!sessionClosed) connection.close();
		publish.close();
		subscribe.close();
	}
}

async function main() {
	const params = new URLSearchParams(location.hash.slice(1));
	let retry: { timer: ReturnType<typeof setTimeout>; message: string } | undefined;
	editConnection.onclick = () => {
		if (retry) {
			clearTimeout(retry.timer);
			setStatus(retry.message);
			retry = undefined;
		}
		showForm(params);
		const field = params.has("ticket") ? "link" : "relay";
		(form.elements.namedItem(field) as HTMLInputElement).focus();
	};
	const showFailure = (message: string) => {
		setStatus(message);
		editConnection.hidden = false;
	};
	let target: Target | undefined;
	try {
		target = await parseTarget(params);
	} catch (err) {
		showFailure(err instanceof Error ? err.message : "Invalid connection details. Check the viewer link.");
		return showForm(params);
	}
	if (!target) {
		setStatus("not connected");
		return showForm(params);
	}
	if (!("VideoDecoder" in window)) return showFailure("this browser lacks WebCodecs; use Chrome, Edge or Safari 17+");
	try {
		await run(target);
	} catch (err) {
		console.warn(err);
		if (err instanceof ConnectionError) return showFailure(err.message);
		if (err instanceof Moq.Error.Session && err.code === Moq.SessionCode.Unauthorized) {
			return showFailure(target.direct
				? "The host rejected the access token. Ask for a fresh ticket and try again."
				: "The relay rejected the connection credentials. Ask for a fresh viewer link and try again.");
		}
		const hint = target.direct ? "Check that the host is running and the ticket is current." : "Check your network and the relay URL.";
		const message = `Connection failed. ${hint}`;
		showFailure(`${message} Reconnecting…`);
		retry = { timer: setTimeout(() => location.reload(), 2000), message };
	}
}

void main();
