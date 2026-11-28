use std::{
	fs,
	path::{Path, PathBuf},
};

use moqdesk_proto::{CursorUpdate, InputEvent};

const FIXTURE_DIR: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../fixtures/wire");

fn key_press() -> InputEvent {
	InputEvent::Key {
		hid: 0xe4,
		pressed: true,
	}
}

fn cursor_shape() -> CursorUpdate {
	CursorUpdate::Shape {
		x: -129,
		y: 257,
		width: 2,
		height: 1,
		hot_x: 1,
		hot_y: 0,
		rgba: vec![0x12, 0x34, 0x56, 0xff, 0x78, 0x9a, 0xbc, 0x80],
	}
}

fn fixture_path(name: &str) -> PathBuf {
	Path::new(FIXTURE_DIR).join(name)
}

fn read_fixture(name: &str) -> Vec<u8> {
	let contents = fs::read_to_string(fixture_path(name)).expect("read wire fixture");
	hex::decode(contents.trim()).expect("decode wire fixture hex")
}

#[test]
fn golden_key_press() {
	let event = key_press();
	let bytes = read_fixture("key-press.hex");
	assert_eq!(event.encode(), bytes);
	assert_eq!(InputEvent::decode(&bytes).unwrap(), event);
}

#[test]
fn golden_cursor_shape() {
	let shape = cursor_shape();
	let bytes = read_fixture("cursor-shape.hex");
	assert_eq!(shape.encode(), bytes);
	assert_eq!(CursorUpdate::decode(&bytes).unwrap(), shape);
}

#[test]
#[ignore = "rewrites the shared wire fixtures"]
fn regenerate_wire_fixtures() {
	for (name, bytes) in [
		("key-press.hex", key_press().encode()),
		("cursor-shape.hex", cursor_shape().encode()),
	] {
		fs::write(fixture_path(name), format!("{}\n", hex::encode(bytes))).expect("write wire fixture");
	}
}
