//! Opt-in local OS clipboard synchronization for the native viewer.

use std::sync::mpsc::{self, TryRecvError};
use std::time::Duration;

use moqdesk_proto::{InputEvent, MAX_CLIPBOARD_BYTES};
use tokio::sync::mpsc::UnboundedSender;

const POLL: Duration = Duration::from_millis(50);

pub struct Handle {
	remote_tx: mpsc::Sender<String>,
}

impl Handle {
	pub fn set_remote(&self, text: String) {
		let _ = self.remote_tx.send(text);
	}
}

pub fn spawn(input: Option<UnboundedSender<InputEvent>>) -> Handle {
	let (remote_tx, remote_rx) = mpsc::channel::<String>();
	std::thread::Builder::new()
		.name("clipboard".into())
		.spawn(move || run(remote_rx, input))
		.expect("failed to spawn clipboard thread");
	Handle { remote_tx }
}

fn run(remote_rx: mpsc::Receiver<String>, input: Option<UnboundedSender<InputEvent>>) {
	let mut board = match arboard::Clipboard::new() {
		Ok(board) => board,
		Err(err) => {
			tracing::warn!(%err, "local clipboard unavailable; clipboard sync disabled");
			return;
		}
	};

	// Snapshot the pre-existing local clipboard so connecting does not immediately push it to the host.
	let mut last_synced = board.get_text().ok();

	loop {
		let mut latest_remote = None;
		loop {
			match remote_rx.try_recv() {
				Ok(text) => latest_remote = Some(text),
				Err(TryRecvError::Empty) => break,
				Err(TryRecvError::Disconnected) => return,
			}
		}

		if let Some(text) = latest_remote
			&& text.len() <= MAX_CLIPBOARD_BYTES
			&& last_synced.as_deref() != Some(text.as_str())
		{
			match board.set_text(text.clone()) {
				Ok(()) => {
					tracing::debug!(bytes = text.len(), "updated local clipboard from host");
					last_synced = Some(text);
				}
				Err(err) => tracing::debug!(%err, "failed to set local clipboard"),
			}
		}

		if let Some(input) = &input
			&& let Ok(text) = board.get_text()
			&& !text.is_empty()
			&& text.len() <= MAX_CLIPBOARD_BYTES
			&& last_synced.as_deref() != Some(text.as_str())
		{
			tracing::debug!(bytes = text.len(), "sending local clipboard to host");
			last_synced = Some(text.clone());
			if input.send(InputEvent::Clipboard(text)).is_err() {
				return;
			}
		}

		std::thread::sleep(POLL);
	}
}
