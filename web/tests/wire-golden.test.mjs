import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";

import { decodeCursor, encodeInput } from "../src/proto.ts";

function readFixture(name) {
	return readFileSync(new URL(`../../fixtures/wire/${name}`, import.meta.url), "utf8").trim();
}

test("encodes a key press to the Rust wire bytes", () => {
	const encoded = encodeInput({ type: "Key", hid: 0xe4, pressed: true });
	assert.equal(Buffer.from(encoded).toString("hex"), readFixture("key-press.hex"));
});

test("decodes the Rust cursor shape wire bytes", () => {
	const bytes = Uint8Array.from(Buffer.from(readFixture("cursor-shape.hex"), "hex"));
	assert.deepEqual(decodeCursor(bytes), {
		type: "Shape",
		x: -129,
		y: 257,
		width: 2,
		height: 1,
		hotX: 1,
		hotY: 0,
		rgba: Uint8Array.of(0x12, 0x34, 0x56, 0xff, 0x78, 0x9a, 0xbc, 0x80),
	});
});
