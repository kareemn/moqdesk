use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::ErrorKind;
use std::net::IpAddr;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use aws_lc_rs::digest::{SHA256, digest};
use time::{Duration, OffsetDateTime};
use x509_parser::{extensions::GeneralName, pem::parse_x509_pem};

const VALIDITY: Duration = Duration::days(14);
const RENEW_BEFORE: Duration = Duration::hours(1);
const MAX_COMPONENT_LEN: usize = 255;

pub fn default_dir(name: &str, host: &str) -> Result<PathBuf> {
	let state = match std::env::var_os("XDG_STATE_HOME").map(PathBuf::from) {
		Some(path) if path.is_absolute() => path,
		_ => std::env::home_dir()
			.context("cannot determine a state directory; pass --identity")?
			.join(".local/state"),
	};
	Ok(state.join("moqdesk").join(identity_subdir(name, host)))
}

fn identity_subdir(name: &str, host: &str) -> PathBuf {
	let host = host
		.parse::<IpAddr>()
		.map(|ip| ip.to_string())
		.unwrap_or_else(|_| host.to_ascii_lowercase());
	PathBuf::from(component("desk", name)).join(component("host", &host))
}

fn component(kind: &str, value: &str) -> String {
	let encoded: String = url::form_urlencoded::byte_serialize(value.as_bytes()).collect();
	if kind.len() + 1 + encoded.len() <= MAX_COMPONENT_LEN {
		return format!("{kind}-{encoded}");
	}
	let hash: String = digest(&SHA256, value.as_bytes())
		.as_ref()
		.iter()
		.map(|byte| format!("{byte:02x}"))
		.collect();
	// The readable form percent-encodes '~', keeping the digest namespace separate.
	format!("{kind}-~{hash}")
}

pub struct Prepared {
	path: PathBuf,
	replacement: Option<Replacement>,
	_lock: File,
}

struct Replacement {
	path: PathBuf,
	reason: Option<&'static str>,
}

impl Drop for Replacement {
	fn drop(&mut self) {
		let _ = fs::remove_file(&self.path);
	}
}

impl Prepared {
	pub fn load_path(&self) -> PathBuf {
		self.replacement
			.as_ref()
			.map_or(&self.path, |replacement| &replacement.path)
			.clone()
	}

	pub fn commit(self) -> Result<PathBuf> {
		if let Some(replacement) = &self.replacement {
			fs::rename(&replacement.path, &self.path)
				.with_context(|| format!("could not save direct identity to {}", self.path.display()))?;
			if let Some(reason) = replacement.reason {
				tracing::warn!(reason, "direct identity changed; share the new ticket");
			}
		}
		Ok(self.path)
	}
}

pub fn prepare(dir: &Path, host: &str, rotate: bool) -> Result<Prepared> {
	prepare_at(dir, host, rotate, OffsetDateTime::now_utc())
		.with_context(|| format!("could not prepare direct identity in {}", dir.display()))
}

fn prepare_at(dir: &Path, host: &str, rotate: bool, now: OffsetDateTime) -> Result<Prepared> {
	DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
	let lock = OpenOptions::new()
		.write(true)
		.create(true)
		.truncate(false)
		.mode(0o600)
		.open(dir.join("identity.lock"))?;
	lock.lock()?;

	let path = dir.join("identity.pem");
	let reason = if rotate {
		Some("requested rotation")
	} else {
		match fs::read(&path) {
			Ok(pem) => match renewal_reason(&pem, host, now)
				.context("invalid saved certificate; pass --rotate-identity to replace it")?
			{
				None => {
					return Ok(Prepared {
						path,
						replacement: None,
						_lock: lock,
					});
				}
				reason => reason,
			},
			Err(err) if err.kind() == ErrorKind::NotFound => None,
			Err(err) => return Err(err.into()),
		}
	};

	let key = rcgen::KeyPair::generate()?;
	let mut params = rcgen::CertificateParams::new(vec![host.to_owned(), "localhost".into()])?;
	params.not_before = now - Duration::days(1);
	params.not_after = params.not_before + VALIDITY;
	let cert = params.self_signed(&key)?;
	let pem = cert.pem() + &key.serialize_pem();

	// One PEM keeps the key and certificate together across an interrupted rotation.
	let replacement = Replacement {
		path: dir.join(format!(".identity-{}.pem", crate::random_token())),
		reason,
	};
	crate::write_private(&replacement.path, &pem, true)?;
	Ok(Prepared {
		path,
		replacement: Some(replacement),
		_lock: lock,
	})
}

fn renewal_reason(pem: &[u8], host: &str, now: OffsetDateTime) -> Result<Option<&'static str>> {
	let (_, pem) = parse_x509_pem(pem).map_err(|_| anyhow::anyhow!("invalid certificate PEM"))?;
	ensure!(pem.label == "CERTIFICATE", "expected a certificate PEM block");
	let cert = pem.parse_x509()?;
	let validity = cert.validity();
	let not_before = validity.not_before.to_datetime();
	let not_after = validity.not_after.to_datetime();
	if now < not_before || now + RENEW_BEFORE >= not_after || not_after - not_before > VALIDITY {
		return Ok(Some("certificate outside its usable validity window"));
	}

	let ip = host.parse::<IpAddr>();
	let covers_host = cert.subject_alternative_name()?.is_some_and(|san| {
		san.value.general_names.iter().any(|name| match (name, &ip) {
			(GeneralName::IPAddress(bytes), Ok(IpAddr::V4(ip))) => *bytes == ip.octets(),
			(GeneralName::IPAddress(bytes), Ok(IpAddr::V6(ip))) => *bytes == ip.octets(),
			(GeneralName::DNSName(name), Err(_)) => name.eq_ignore_ascii_case(host),
			_ => false,
		})
	});
	Ok((!covers_host).then_some("certificate does not cover the advertised host"))
}

#[cfg(test)]
mod tests {
	use std::os::unix::fs::PermissionsExt;

	use super::*;

	struct State(PathBuf);

	impl State {
		fn new() -> Self {
			Self(std::env::temp_dir().join(format!("moqdesk-identity-{}", crate::random_token())))
		}
	}

	impl Drop for State {
		fn drop(&mut self) {
			let _ = fs::remove_dir_all(&self.0);
		}
	}

	#[test]
	fn identity_path_is_scoped_to_both_desk_and_host() {
		let path = identity_subdir("team/desk", "127.0.0.1");
		assert_eq!(path, Path::new("desk-team%2Fdesk/host-127.0.0.1"));
		assert_ne!(path, identity_subdir("team/desk", "::1"));
		assert_ne!(path, identity_subdir("other/desk", "127.0.0.1"));
		assert_eq!(identity_subdir("..", "::1"), Path::new("desk-../host-%3A%3A1"));
	}

	#[test]
	fn equivalent_host_spellings_share_an_identity_path() {
		assert_eq!(
			identity_subdir("desk", "Desk.Example"),
			identity_subdir("desk", "desk.example")
		);
		assert_eq!(
			identity_subdir("desk", "0:0:0:0:0:0:0:1"),
			identity_subdir("desk", "::1")
		);
	}

	#[test]
	fn long_encoded_paths_still_fit_the_filesystem() {
		let dir = State::new();
		let name = "é".repeat(100);
		let path = identity_subdir(&name, "localhost");
		let desk = path.parent().unwrap().to_str().unwrap();
		assert_eq!(desk.len(), "desk-~".len() + 64);
		assert_eq!(path, identity_subdir(&name, "localhost"));
		assert_ne!(path, identity_subdir(&format!("{name}2"), "localhost"));
		assert_ne!(path, identity_subdir(desk.strip_prefix("desk-").unwrap(), "localhost"));
		assert_eq!(component("desk", &"a".repeat(250)).len(), MAX_COMPONENT_LEN);
		assert_eq!(component("host", &"a".repeat(251)).len(), "host-~".len() + 64);

		let path = prepare(&dir.0.join(path), "localhost", false)
			.unwrap()
			.commit()
			.unwrap();
		assert!(path.is_file());
	}

	#[test]
	fn renews_before_expiration() {
		let dir = State::new();
		let now = OffsetDateTime::now_utc();
		let path = prepare_at(&dir.0, "desk.test", false, now).unwrap().commit().unwrap();
		let original = fs::read(&path).unwrap();
		assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);

		prepare_at(&dir.0, "desk.test", false, now + Duration::days(12))
			.unwrap()
			.commit()
			.unwrap();
		assert_eq!(fs::read(&path).unwrap(), original);
		prepare_at(&dir.0, "desk.test", false, now + Duration::days(13) - RENEW_BEFORE)
			.unwrap()
			.commit()
			.unwrap();
		assert_ne!(fs::read(&path).unwrap(), original);
	}

	#[test]
	fn renews_when_advertised_host_is_not_covered() {
		let dir = State::new();
		let now = OffsetDateTime::now_utc();
		let path = prepare_at(&dir.0, "127.0.0.1", false, now).unwrap().commit().unwrap();
		let original = fs::read(&path).unwrap();

		prepare_at(&dir.0, "localhost", false, now).unwrap().commit().unwrap();
		assert_eq!(fs::read(&path).unwrap(), original);
		prepare_at(&dir.0, "::1", false, now).unwrap().commit().unwrap();
		let renewed = fs::read(&path).unwrap();
		assert_ne!(renewed, original);
		assert_eq!(renewal_reason(&renewed, "::1", now).unwrap(), None);
	}

	#[test]
	fn corrupt_identity_is_not_silently_replaced() {
		let dir = State::new();
		let now = OffsetDateTime::now_utc();
		let path = prepare_at(&dir.0, "localhost", false, now).unwrap().commit().unwrap();
		fs::write(&path, "invalid").unwrap();

		let err = prepare(&dir.0, "localhost", false).err().unwrap();
		assert!(format!("{err:#}").contains("--rotate-identity"));
		assert_eq!(fs::read_to_string(&path).unwrap(), "invalid");
		prepare_at(&dir.0, "localhost", true, now).unwrap().commit().unwrap();
		assert_eq!(
			renewal_reason(&fs::read(path).unwrap(), "localhost", now).unwrap(),
			None
		);
	}

	#[test]
	fn dropping_an_uncommitted_rotation_preserves_the_previous_identity() {
		let dir = State::new();
		let path = prepare(&dir.0, "localhost", false).unwrap().commit().unwrap();
		let original = fs::read(&path).unwrap();
		let rotation = prepare(&dir.0, "localhost", true).unwrap();
		let pending = rotation.load_path();
		assert_ne!(fs::read(&pending).unwrap(), original);
		assert_eq!(fs::read(&path).unwrap(), original);

		drop(rotation);
		assert!(!pending.exists());
		assert_eq!(fs::read(&path).unwrap(), original);
	}
}
