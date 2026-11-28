//! Bidirectional X11 CLIPBOARD sync using XFixes selection notifications.

use std::sync::mpsc;
use std::time::Duration;

use anyhow::{Context, Result};
use moqdesk_proto::{ClipboardUpdate, MAX_CLIPBOARD_BYTES};
use x11rb::connection::Connection;
use x11rb::protocol::Event;
use x11rb::protocol::xfixes::{ConnectionExt as _, SelectionEventMask};
use x11rb::protocol::xproto::{
	Atom, AtomEnum, ConnectionExt as _, CreateWindowAux, EventMask, PropMode, Property, SELECTION_NOTIFY_EVENT,
	SelectionNotifyEvent, SelectionRequestEvent, WindowClass,
};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

use crate::clock::Clock;

const POLL: Duration = Duration::from_millis(15);

struct Atoms {
	clipboard: Atom,
	utf8_string: Atom,
	string: Atom,
	text: Atom,
	text_plain_utf8: Atom,
	text_plain: Atom,
	targets: Atom,
	incr: Atom,
	prop: Atom,
}

impl Atoms {
	fn intern(conn: &RustConnection) -> Result<Self> {
		let clipboard = conn.intern_atom(false, b"CLIPBOARD")?;
		let utf8_string = conn.intern_atom(false, b"UTF8_STRING")?;
		let string = conn.intern_atom(false, b"STRING")?;
		let text = conn.intern_atom(false, b"TEXT")?;
		let text_plain_utf8 = conn.intern_atom(false, b"text/plain;charset=utf-8")?;
		let text_plain = conn.intern_atom(false, b"text/plain")?;
		let targets = conn.intern_atom(false, b"TARGETS")?;
		let incr = conn.intern_atom(false, b"INCR")?;
		let prop = conn.intern_atom(false, b"MOQDESK_CLIPBOARD")?;
		Ok(Self {
			clipboard: clipboard.reply()?.atom,
			utf8_string: utf8_string.reply()?.atom,
			string: string.reply()?.atom,
			text: text.reply()?.atom,
			text_plain_utf8: text_plain_utf8.reply()?.atom,
			text_plain: text_plain.reply()?.atom,
			targets: targets.reply()?.atom,
			incr: incr.reply()?.atom,
			prop: prop.reply()?.atom,
		})
	}
}

pub fn run(
	display: Option<&str>,
	mut track: moq_net::track::Producer,
	clock: Clock,
	seal: Option<moqdesk_proto::e2e::Sealer>,
	rx: Option<mpsc::Receiver<String>>,
) -> Result<()> {
	let (conn, screen_num) = x11rb::connect(display).context("failed to connect to the X server")?;
	conn.xfixes_query_version(5, 0)?
		.reply()
		.context("XFixes is required for clipboard sync")?;
	let atoms = Atoms::intern(&conn)?;
	let root = conn.setup().roots[screen_num].root;

	let window = conn.generate_id()?;
	conn.create_window(
		0,
		window,
		root,
		0,
		0,
		1,
		1,
		0,
		WindowClass::INPUT_ONLY,
		0,
		&CreateWindowAux::new().event_mask(EventMask::PROPERTY_CHANGE),
	)?
	.check()?;

	conn.xfixes_select_selection_input(
		window,
		atoms.clipboard,
		SelectionEventMask::SET_SELECTION_OWNER
			| SelectionEventMask::SELECTION_WINDOW_DESTROY
			| SelectionEventMask::SELECTION_CLIENT_CLOSE,
	)?
	.check()?;

	let mut owned_text: Option<String> = None;
	let mut last_published: Option<String> = None;
	let mut seq = 0u64;
	let mut pending_fallback = false;
	let mut incr_buf: Option<(Vec<u8>, bool)> = None;

	// Publish any existing clipboard content on startup so late-joining viewers see it.
	if conn.get_selection_owner(atoms.clipboard)?.reply()?.owner != x11rb::NONE {
		pending_fallback = true;
		conn.convert_selection(
			window,
			atoms.clipboard,
			atoms.utf8_string,
			atoms.prop,
			x11rb::CURRENT_TIME,
		)?;
	}
	conn.flush()?;

	loop {
		if let Some(rx) = &rx {
			let mut latest = None;
			while let Ok(text) = rx.try_recv() {
				latest = Some(text);
			}
			if let Some(text) = latest
				&& text.len() <= MAX_CLIPBOARD_BYTES
			{
				owned_text = Some(text.clone());
				conn.set_selection_owner(window, atoms.clipboard, x11rb::CURRENT_TIME)?;
				conn.flush()?;
				publish(&mut track, &clock, seal.as_ref(), &mut seq, &mut last_published, text)?;
			}
		}

		while let Some(event) = conn.poll_for_event()? {
			match event {
				Event::XfixesSelectionNotify(ev) if ev.selection == atoms.clipboard => {
					if ev.owner == x11rb::NONE {
						incr_buf = None;
						pending_fallback = false;
						if last_published.as_deref().is_some_and(|s| !s.is_empty()) {
							publish(
								&mut track,
								&clock,
								seal.as_ref(),
								&mut seq,
								&mut last_published,
								String::new(),
							)?;
						}
					} else if ev.owner != window {
						incr_buf = None;
						pending_fallback = true;
						conn.convert_selection(
							window,
							atoms.clipboard,
							atoms.utf8_string,
							atoms.prop,
							x11rb::CURRENT_TIME,
						)?;
						conn.flush()?;
					}
				}
				Event::SelectionNotify(ev) if ev.requestor == window && ev.selection == atoms.clipboard => {
					if ev.property == x11rb::NONE {
						if pending_fallback && ev.target == atoms.utf8_string {
							pending_fallback = false;
							conn.convert_selection(
								window,
								atoms.clipboard,
								atoms.string,
								atoms.prop,
								x11rb::CURRENT_TIME,
							)?;
							conn.flush()?;
						}
					} else {
						pending_fallback = false;
						let reply = conn
							.get_property(
								true,
								window,
								ev.property,
								AtomEnum::ANY,
								0,
								(MAX_CLIPBOARD_BYTES / 4 + 16) as u32,
							)?
							.reply()?;
						if reply.type_ == atoms.incr {
							incr_buf = Some((Vec::new(), ev.target == atoms.string));
						} else if reply.format == 8 && reply.value.len() <= MAX_CLIPBOARD_BYTES {
							let text = decode_text(&reply.value, reply.type_ == atoms.string);
							publish(&mut track, &clock, seal.as_ref(), &mut seq, &mut last_published, text)?;
						}
					}
				}
				Event::PropertyNotify(ev)
					if ev.window == window && ev.atom == atoms.prop && ev.state == Property::NEW_VALUE =>
				{
					if let Some((mut buf, is_latin1)) = incr_buf.take() {
						let reply = conn
							.get_property(
								true,
								window,
								atoms.prop,
								AtomEnum::ANY,
								0,
								(MAX_CLIPBOARD_BYTES / 4 + 16) as u32,
							)?
							.reply()?;
						if reply.value.is_empty() {
							let text = decode_text(&buf, is_latin1);
							publish(&mut track, &clock, seal.as_ref(), &mut seq, &mut last_published, text)?;
						} else if reply.format == 8 && buf.len() + reply.value.len() <= MAX_CLIPBOARD_BYTES {
							buf.extend_from_slice(&reply.value);
							incr_buf = Some((buf, is_latin1));
						} else {
							tracing::warn!("ignoring oversize INCR clipboard payload");
						}
					}
				}
				Event::SelectionRequest(req) if req.selection == atoms.clipboard => {
					handle_request(&conn, &atoms, &req, owned_text.as_deref())?;
				}
				Event::SelectionClear(ev) if ev.selection == atoms.clipboard => {
					owned_text = None;
				}
				_ => {}
			}
		}

		std::thread::sleep(POLL);
	}
}

fn decode_text(bytes: &[u8], is_latin1: bool) -> String {
	if is_latin1 {
		bytes.iter().map(|&b| b as char).collect()
	} else {
		String::from_utf8_lossy(bytes).into_owned()
	}
}

fn encode_latin1(text: &str) -> Vec<u8> {
	text.chars().map(|c| u8::try_from(c as u32).unwrap_or(b'?')).collect()
}

fn handle_request(
	conn: &RustConnection,
	atoms: &Atoms,
	req: &SelectionRequestEvent,
	owned_text: Option<&str>,
) -> Result<()> {
	let property = if req.property == x11rb::NONE {
		req.target
	} else {
		req.property
	};
	let reply_property = match owned_text {
		Some(_) if req.target == atoms.targets => {
			let supported = [
				atoms.targets,
				atoms.utf8_string,
				atoms.text_plain_utf8,
				atoms.text_plain,
				atoms.text,
				atoms.string,
			];
			conn.change_property32(PropMode::REPLACE, req.requestor, property, AtomEnum::ATOM, &supported)?;
			property
		}
		Some(text) if req.target == atoms.string => {
			let latin1 = encode_latin1(text);
			conn.change_property8(PropMode::REPLACE, req.requestor, property, atoms.string, &latin1)?;
			property
		}
		Some(text)
			if req.target == atoms.utf8_string
				|| req.target == atoms.text_plain_utf8
				|| req.target == atoms.text_plain
				|| req.target == atoms.text =>
		{
			let prop_type = if req.target == atoms.text {
				atoms.utf8_string
			} else {
				req.target
			};
			conn.change_property8(PropMode::REPLACE, req.requestor, property, prop_type, text.as_bytes())?;
			property
		}
		_ => x11rb::NONE,
	};
	let notify = SelectionNotifyEvent {
		response_type: SELECTION_NOTIFY_EVENT,
		sequence: 0,
		time: req.time,
		requestor: req.requestor,
		selection: req.selection,
		target: req.target,
		property: reply_property,
	};
	conn.send_event(false, req.requestor, EventMask::NO_EVENT, notify)?;
	conn.flush()?;
	Ok(())
}

fn publish(
	track: &mut moq_net::track::Producer,
	clock: &Clock,
	seal: Option<&moqdesk_proto::e2e::Sealer>,
	seq: &mut u64,
	last_published: &mut Option<String>,
	text: String,
) -> Result<()> {
	if text.len() > MAX_CLIPBOARD_BYTES || last_published.as_deref() == Some(text.as_str()) {
		return Ok(());
	}
	*seq += 1;
	let payload = ClipboardUpdate {
		seq: *seq,
		text: text.clone(),
	}
	.encode();
	let payload = seal.map_or(payload.clone(), |s| s.seal(&payload));
	let mut group = track.append_group()?;
	group.write_frame(clock.now(), payload)?;
	group.finish()?;
	tracing::debug!(seq = *seq, bytes = text.len(), "published clipboard");
	*last_published = Some(text);
	Ok(())
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn decode_text_utf8_and_latin1() {
		assert_eq!(decode_text("café 日本語".as_bytes(), false), "café 日本語");
		assert_eq!(decode_text(&[b'c', b'a', b'f', 0xe9], true), "café");
	}

	#[test]
	fn encode_latin1_replaces_non_latin1() {
		assert_eq!(
			encode_latin1("café 日本"),
			vec![b'c', b'a', b'f', 0xe9, b' ', b'?', b'?']
		);
	}
}
