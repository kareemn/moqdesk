//! MoQ session: subscribes to the host's video and cursor tracks and publishes input.

use std::sync::mpsc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use moqdesk_proto::{CURSOR_TRACK, CursorUpdate, INPUT_TRACK, InputEvent, VIDEO_TRACK, VIEWER_PREFIX};
use tokio::sync::mpsc::UnboundedReceiver;

use crate::decode::Packet;

pub struct Target {
	pub url: url::Url,
	pub name: String,
	pub fingerprint: Option<String>,
	pub insecure: bool,
	/// End-to-end key shared by the host (relay mode).
	pub key: Option<moqdesk_proto::e2e::Cipher>,
}

pub enum Update {
	Cursor(CursorUpdate),
	Status(String),
}

pub async fn run(
	target: Target,
	input: UnboundedReceiver<InputEvent>,
	packets: mpsc::Sender<Packet>,
	updates: impl Fn(Update) + Send + Sync + 'static,
) -> Result<()> {
	let local = moq_tokio::origin::spawn();
	let path = format!("{VIEWER_PREFIX}/{}/{}", target.name, random_id());
	let broadcast = local
		.create_broadcast(&path)
		.context("failed to create viewer broadcast")?;
	broadcast.announce(Default::default())?;
	let info = moq_net::track::Info::default()
		.with_timescale(moq_net::Timescale::MICRO)
		.with_priority(u8::MAX)
		.with_max_age(Duration::from_secs(2));
	let input_track = broadcast.create_track(INPUT_TRACK, info)?;
	let input_seal = target
		.key
		.as_ref()
		.map(|c| (c.clone(), moqdesk_proto::e2e::aad(&path, INPUT_TRACK)));
	tokio::spawn(publish_input(input_track, input, input_seal));

	let remote = moq_tokio::origin::spawn();
	let mut config = moq_tokio::connect::Config::default();
	if let Some(fp) = target.fingerprint {
		config.tls.fingerprint = vec![fp];
	}
	if target.insecure {
		config.tls.insecure = Some(true);
	}
	let client = config
		.init(Default::default())?
		.with_publisher(&local)
		.with_subscriber(remote.clone());
	updates(Update::Status(format!(
		"connecting to {}",
		target.url.host_str().unwrap_or_default()
	)));
	let connection = client.connect(target.url);

	let consumer = remote.consume();
	let seal = |track: &str| {
		target
			.key
			.as_ref()
			.map(|c| moqdesk_proto::e2e::Sealer::new(c, &target.name, track))
	};
	let watch = async {
		let mut announced = consumer.announced();
		loop {
			let update = announced.next().await.context("origin closed")?;
			if update.prefix.to_string() != target.name || !update.kind.is_active() {
				continue;
			}
			updates(Update::Status("connected".into()));
			let desk = consumer.request_broadcast(target.name.as_str()).await?;
			let res = tokio::select! {
				res = video(&desk, &packets, seal(VIDEO_TRACK)) => res,
				res = cursor(&desk, &updates, seal(CURSOR_TRACK)) => res,
			};
			tracing::info!(?res, "desktop went away");
			updates(Update::Status("waiting for host".into()));
		}
	};
	tokio::select! {
		res = connection.closed() => res.context("connection closed"),
		res = watch => res,
	}
}

fn random_id() -> String {
	let mut bytes = [0u8; 8];
	getrandom::fill(&mut bytes).expect("no OS randomness");
	bytes.iter().map(|b| format!("{b:02x}")).collect()
}

async fn publish_input(
	track: moq_net::track::Producer,
	mut rx: UnboundedReceiver<InputEvent>,
	seal: Option<(moqdesk_proto::e2e::Cipher, String)>,
) -> Result<()> {
	let mut counter = 0u64;
	let epoch = Instant::now();
	let mut group: Option<(moq_net::group::Producer, Instant)> = None;
	while let Some(event) = rx.recv().await {
		// Rotate groups so the host's bounded subscription never has to buffer a long history.
		if group
			.as_ref()
			.is_none_or(|(_, started)| started.elapsed() > Duration::from_secs(1))
		{
			if let Some((old, _)) = group.take() {
				let _ = old.finish();
			}
			group = Some((track.append_group()?, Instant::now()));
		}
		let (g, _) = group.as_mut().unwrap();
		let ts = moq_net::Timestamp::new(epoch.elapsed().as_micros() as u64, moq_net::Timescale::MICRO)?;
		let payload = match &seal {
			Some((cipher, aad)) => {
				counter += 1;
				moqdesk_proto::e2e::seal_input(cipher, aad, counter, &event.encode())
			}
			None => event.encode(),
		};
		g.write_frame(ts, payload)?;
	}
	if let Some((g, _)) = group {
		let _ = g.finish();
	}
	let _ = track.finish();
	Ok(())
}

/// Follow the live edge: whenever a newer group (GOP) arrives, abandon the current one.
async fn video(
	desk: &moq_net::broadcast::Consumer,
	packets: &mpsc::Sender<Packet>,
	seal: Option<moqdesk_proto::e2e::Sealer>,
) -> Result<()> {
	let mut sub = desk.track(VIDEO_TRACK)?.subscribe(None).await?;
	let mut current: Option<(u64, moq_net::group::Consumer, bool)> = None;
	loop {
		tokio::select! {
			biased;
			group = sub.recv_group() => {
				let Some(group) = group? else { return Ok(()) };
				let seq = group.sequence;
				if current.as_ref().is_none_or(|(cur, _, _)| seq > *cur) {
					eprintln!("LAT G {seq} {} {}", current.as_ref().map_or(u64::MAX, |(s, _, _)| *s), crate::latency::now());
					current = Some((seq, group, true));
				}
			}
			frame = async { current.as_mut().unwrap().1.read_frame().await }, if current.is_some() => {
				let assembled = crate::latency::now();
				// An error means the group expired or was aborted; wait for the next one.
				let Ok(Some(frame)) = frame.inspect_err(|err| tracing::debug!(%err, "video group ended early")) else {
					eprintln!("LAT E {} {}", current.as_ref().unwrap().0, assembled);
					current = None;
					continue;
				};
				let (seq, _, first) = current.as_mut().unwrap();
				let payload = match &seal {
					Some(seal) => match seal.open(&frame.payload) {
						Ok(plain) => bytes::Bytes::from(plain),
						Err(err) => {
							tracing::warn!(%err, "dropping video frame (wrong key?)");
							continue;
						}
					},
					None => frame.payload,
				};
				let frame = hang::container::Frame::decode(payload)?;
				let prepared = crate::latency::now();
				let packet = Packet { group: *seq, keyframe: std::mem::take(first), stamp: frame.timestamp.as_micros(), assembled, prepared, data: frame.payload };
				eprintln!("LAT N {} {} {assembled}", packet.stamp, packet.group);
				if packets.send(packet).is_err() {
					return Ok(());
				}
			}
		}
	}
}

async fn cursor(
	desk: &moq_net::broadcast::Consumer,
	updates: &impl Fn(Update),
	seal: Option<moqdesk_proto::e2e::Sealer>,
) -> Result<()> {
	let mut sub = desk.track(CURSOR_TRACK)?.subscribe(None).await?;
	let mut current: Option<(u64, moq_net::group::Consumer)> = None;
	loop {
		tokio::select! {
			biased;
			group = sub.recv_group() => {
				let Some(group) = group? else { return Ok(()) };
				let seq = group.sequence;
				if current.as_ref().is_none_or(|(cur, _)| seq > *cur) {
					current = Some((seq, group));
				}
			}
			frame = async { current.as_mut().unwrap().1.read_frame().await }, if current.is_some() => {
				let Ok(Some(frame)) = frame.inspect_err(|err| tracing::debug!(%err, "cursor group ended early")) else {
					current = None;
					continue;
				};
				let payload = match &seal {
					Some(seal) => match seal.open(&frame.payload) {
						Ok(plain) => plain,
						Err(_) => continue,
					},
					None => frame.payload.to_vec(),
				};
				match CursorUpdate::decode(&payload) {
					Ok(update) => {
						if let CursorUpdate::Shape { width, height, hot_x, hot_y, .. } = &update {
							tracing::debug!(width, height, hot_x, hot_y, "cursor shape");
						}
						updates(Update::Cursor(update))
					}
					Err(err) => tracing::warn!(%err, "bad cursor message"),
				}
			}
		}
	}
}
