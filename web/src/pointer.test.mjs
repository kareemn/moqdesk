import assert from "node:assert/strict";
import { test } from "node:test";
import { startPointerInput } from "./pointer.ts";
import { Button } from "./proto.ts";

function setup(height = 800) {
	const captured = [];
	const events = [];
	const canvas = Object.assign(new EventTarget(), {
		width: 800,
		height: 400,
		getBoundingClientRect: () => ({ left: 50, top: 70, width: 800, height }),
		focus: () => {},
		setPointerCapture: (id) => captured.push(id),
	});
	const dispatch = (type, clientX, clientY, pointerId = 1) => {
		canvas.dispatchEvent(Object.assign(new Event(type, { cancelable: true }), { clientX, clientY, pointerId, button: 0 }));
	};
	startPointerInput(canvas, (event) => events.push(event));
	return { captured, events, dispatch };
}

test("presses in either horizontal or vertical margins send no pointer input or capture", () => {
	for (const [height, downX, downY, upX, upY] of [
		[800, 450, 269, 450, 269],
		[800, 450, 670, 450, 470],
		[200, 249, 170, 249, 170],
		[200, 650, 170, 450, 170],
	]) {
		const { captured, events, dispatch } = setup(height);
		dispatch("pointerdown", downX, downY);
		dispatch("pointerup", upX, upY);
		assert.deepEqual(events, []);
		assert.deepEqual(captured, []);
	}
});

test("an image press captures its pointer and clamps its drag and release into the bottom margin", () => {
	const { captured, events, dispatch } = setup();
	dispatch("pointerdown", 450, 470);
	dispatch("pointerup", 500, 750, 2);
	dispatch("pointermove", 500, 750);
	dispatch("pointerup", 500, 750);
	assert.deepEqual(captured, [1]);
	assert.deepEqual(events, [
		{ type: "PointerMove", x: 400, y: 200 },
		{ type: "Button", button: Button.LEFT, pressed: true },
		{ type: "PointerMove", x: 450, y: 399 },
		{ type: "PointerMove", x: 450, y: 399 },
		{ type: "Button", button: Button.LEFT, pressed: false },
	]);
});

test("cancel releases the button for an accepted pointer only", () => {
	const { events, dispatch } = setup();
	dispatch("pointerdown", 450, 269, 2);
	dispatch("pointercancel", 450, 269, 2);
	dispatch("pointerdown", 450, 470);
	dispatch("pointercancel", 450, 269);
	dispatch("pointerup", 450, 470);
	assert.deepEqual(events, [
		{ type: "PointerMove", x: 400, y: 200 },
		{ type: "Button", button: Button.LEFT, pressed: true },
		{ type: "Button", button: Button.LEFT, pressed: false },
	]);
});
