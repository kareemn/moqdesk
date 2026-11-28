import { Button, type InputEvent } from "./proto.ts";

// Map client coordinates to remote pixels, accounting for object-fit: contain letterboxing.
export function layout(canvas: HTMLCanvasElement) {
	const r = canvas.getBoundingClientRect();
	const scale = Math.min(r.width / canvas.width, r.height / canvas.height);
	const w = canvas.width * scale;
	const h = canvas.height * scale;
	return { left: r.left + (r.width - w) / 2, top: r.top + (r.height - h) / 2, scale };
}

export function startPointerInput(canvas: HTMLCanvasElement, send: (ev: InputEvent) => void) {
	const position = (e: PointerEvent) => {
		const l = layout(canvas);
		return { x: (e.clientX - l.left) / l.scale, y: (e.clientY - l.top) / l.scale };
	};
	const move = ({ x, y }: { x: number; y: number }) => {
		send({ type: "PointerMove", x: Math.max(0, Math.min(canvas.width - 1, x)), y: Math.max(0, Math.min(canvas.height - 1, y)) });
	};
	const buttons: Record<number, number> = { 0: Button.LEFT, 1: Button.MIDDLE, 2: Button.RIGHT, 3: Button.BACK, 4: Button.FORWARD };
	const active = new Map<number, number | undefined>();
	canvas.addEventListener("pointermove", (e) => {
		for (const ev of e.getCoalescedEvents?.().slice(-1) ?? [e]) move(position(ev));
	});
	canvas.addEventListener("pointerdown", (e) => {
		e.preventDefault();
		const { x, y } = position(e);
		if (!(x >= 0 && x < canvas.width && y >= 0 && y < canvas.height)) return;
		canvas.focus();
		canvas.setPointerCapture(e.pointerId);
		const button = buttons[e.button];
		active.set(e.pointerId, button);
		move({ x, y });
		if (button !== undefined) send({ type: "Button", button, pressed: true });
	});
	const finish = (e: PointerEvent) => {
		const button = active.get(e.pointerId);
		if (!active.delete(e.pointerId)) return;
		if (e.type === "pointerup") move(position(e));
		if (button !== undefined) send({ type: "Button", button, pressed: false });
	};
	canvas.addEventListener("pointerup", finish);
	canvas.addEventListener("pointercancel", finish);
	canvas.addEventListener("contextmenu", (e) => e.preventDefault());
	return () => active.clear();
}
