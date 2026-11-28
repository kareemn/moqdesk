//! Wire format shared by `moqdesk-host` and `moqdesk-view`.
//!
//! A host publishes one MoQ broadcast (default path [`DEFAULT_DESK`]) with:
//! - `catalog.json`: a [hang](https://docs.rs/hang) catalog, so standard MoQ players can watch.
//! - [`VIDEO_TRACK`]: H.264 Annex B access units in the hang legacy container.
//!   Every group starts with an IDR frame, so a late or lagging viewer can join at any group.
//! - [`CURSOR_TRACK`]: [`CursorUpdate`]s. Each group starts with a [`CursorUpdate::Shape`].
//! - [`CLIPBOARD_TRACK`]: [`ClipboardUpdate`]s when the host enables `--clipboard`.
//!
//! Each viewer publishes a broadcast under [`VIEWER_PREFIX`] with an [`INPUT_TRACK`]
//! carrying [`InputEvent`]s that the host replays.

pub mod e2e;
mod keymap;
mod ticket;

pub use keymap::*;
pub use ticket::*;

use serde::{Deserialize, Serialize};

pub const DEFAULT_DESK: &str = "desk";
pub const VIDEO_TRACK: &str = "video";
pub const CURSOR_TRACK: &str = "cursor";
pub const CLIPBOARD_TRACK: &str = "clipboard";
pub const INPUT_TRACK: &str = "input";
pub const VIEWER_PREFIX: &str = "viewer";
/// Maximum UTF-8 byte length accepted for a single clipboard payload.
pub const MAX_CLIPBOARD_BYTES: usize = 1024 * 1024;

/// Pointer buttons, using X11 numbering.
pub mod button {
	pub const LEFT: u8 = 1;
	pub const MIDDLE: u8 = 2;
	pub const RIGHT: u8 = 3;
	pub const BACK: u8 = 8;
	pub const FORWARD: u8 = 9;
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum InputEvent {
	/// Absolute pointer position in remote framebuffer pixels.
	PointerMove {
		x: u16,
		y: u16,
	},
	Button {
		button: u8,
		pressed: bool,
	},
	/// Scroll in wheel notches; positive `dy` scrolls down, positive `dx` scrolls right.
	Scroll {
		dx: i16,
		dy: i16,
	},
	/// A physical key, identified by its USB HID usage (page 0x07).
	Key {
		hid: u16,
		pressed: bool,
	},
	/// Release every key and button this viewer holds (e.g. the viewer lost focus).
	ReleaseAll,
	/// Ask the host to start a new group with an IDR frame.
	RequestKeyframe,
	/// Set the host's UTF-8 clipboard text (ignored unless the host enabled `--clipboard`).
	Clipboard(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClipboardUpdate {
	/// Strictly increasing host revision; authenticated under E2E encryption to prevent replay.
	pub seq: u64,
	pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum CursorUpdate {
	/// A new cursor image; `rgba` is straight (non-premultiplied) RGBA, `width * height * 4` bytes.
	Shape {
		x: i16,
		y: i16,
		width: u16,
		height: u16,
		hot_x: u16,
		hot_y: u16,
		rgba: Vec<u8>,
	},
	Position {
		x: i16,
		y: i16,
	},
}

#[derive(Debug, thiserror::Error)]
pub enum DecodeError {
	#[error("invalid message: {0}")]
	Postcard(#[from] postcard::Error),
	#[error("clipboard payload exceeds {MAX_CLIPBOARD_BYTES} bytes")]
	ClipboardTooLarge,
}

impl InputEvent {
	pub fn encode(&self) -> Vec<u8> {
		postcard::to_stdvec(self).expect("serializing to a Vec cannot fail")
	}

	pub fn decode(buf: &[u8]) -> Result<Self, DecodeError> {
		if buf.len() > MAX_CLIPBOARD_BYTES + 16 {
			return Err(DecodeError::ClipboardTooLarge);
		}
		let event: Self = postcard::from_bytes(buf)?;
		if let Self::Clipboard(ref text) = event
			&& text.len() > MAX_CLIPBOARD_BYTES
		{
			return Err(DecodeError::ClipboardTooLarge);
		}
		Ok(event)
	}
}

impl ClipboardUpdate {
	pub fn encode(&self) -> Vec<u8> {
		postcard::to_stdvec(self).expect("serializing to a Vec cannot fail")
	}

	pub fn decode(buf: &[u8]) -> Result<Self, DecodeError> {
		if buf.len() > MAX_CLIPBOARD_BYTES + 16 {
			return Err(DecodeError::ClipboardTooLarge);
		}
		let update: Self = postcard::from_bytes(buf)?;
		if update.text.len() > MAX_CLIPBOARD_BYTES {
			return Err(DecodeError::ClipboardTooLarge);
		}
		Ok(update)
	}
}

impl CursorUpdate {
	pub fn encode(&self) -> Vec<u8> {
		postcard::to_stdvec(self).expect("serializing to a Vec cannot fail")
	}

	pub fn decode(buf: &[u8]) -> Result<Self, DecodeError> {
		Ok(postcard::from_bytes(buf)?)
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn input_roundtrip() {
		let events = [
			InputEvent::PointerMove { x: 1919, y: 1079 },
			InputEvent::Button {
				button: button::RIGHT,
				pressed: true,
			},
			InputEvent::Scroll { dx: -1, dy: 3 },
			InputEvent::Key {
				hid: 0x04,
				pressed: false,
			},
			InputEvent::ReleaseAll,
			InputEvent::RequestKeyframe,
			InputEvent::Clipboard("hello 日本語 🚀".into()),
		];
		for event in events {
			assert_eq!(InputEvent::decode(&event.encode()).unwrap(), event);
		}
	}

	#[test]
	fn clipboard_roundtrip_and_wire_format() {
		let update = ClipboardUpdate {
			seq: 3,
			text: "hello 世界".into(),
		};
		let bytes = update.encode();
		// Postcard encodes ClipboardUpdate as varint(seq) || varint(byte_len) || utf8.
		let expected_utf8 = "hello 世界".as_bytes();
		assert_eq!(bytes[0], 3);
		assert_eq!(bytes[1] as usize, expected_utf8.len());
		assert_eq!(&bytes[2..], expected_utf8);
		assert_eq!(ClipboardUpdate::decode(&bytes).unwrap(), update);

		let input = InputEvent::Clipboard("hi".into());
		assert_eq!(input.encode(), vec![6, 2, b'h', b'i']);
	}

	#[test]
	fn clipboard_rejects_oversize() {
		let big = "a".repeat(MAX_CLIPBOARD_BYTES + 1);
		let raw_update = ClipboardUpdate {
			seq: 1,
			text: big.clone(),
		}
		.encode();
		assert!(matches!(
			ClipboardUpdate::decode(&raw_update),
			Err(DecodeError::ClipboardTooLarge)
		));
		let raw_input = InputEvent::Clipboard(big).encode();
		assert!(matches!(
			InputEvent::decode(&raw_input),
			Err(DecodeError::ClipboardTooLarge)
		));
	}

	#[test]
	fn cursor_roundtrip() {
		let shape = CursorUpdate::Shape {
			x: 5,
			y: -2,
			width: 2,
			height: 1,
			hot_x: 1,
			hot_y: 0,
			rgba: vec![1; 8],
		};
		assert_eq!(CursorUpdate::decode(&shape.encode()).unwrap(), shape);
		let pos = CursorUpdate::Position { x: 10, y: 20 };
		assert_eq!(CursorUpdate::decode(&pos.encode()).unwrap(), pos);
	}

	#[test]
	fn rejects_garbage() {
		assert!(InputEvent::decode(&[0xff, 0xff]).is_err());
	}
}
