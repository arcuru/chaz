//! Private, same-host handoff. The synced session carries an opaque UUID and
//! routing only; the bridge resolves neither model paths nor generator stdout.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub const TOOL: &str = "matrix__generate_image";
/// Only the live bridge route can stamp an origin. Reinstalling a route does
/// not inherit its image authority, even if the address is identical.
pub struct ImageRoute([u8; 32]);

impl ImageRoute {
    pub fn new() -> anyhow::Result<Self> {
        let mut key = [0; 32];
        getrandom::fill(&mut key)
            .map_err(|err| anyhow::anyhow!("image route randomness: {err}"))?;
        Ok(Self(key))
    }

    pub fn stamp(&self, origin_event: &str) -> Uuid {
        let digest = blake3::keyed_hash(&self.0, origin_event.as_bytes());
        Uuid::from_bytes(digest.as_bytes()[..16].try_into().expect("16-byte stamp"))
    }
}

/// A terminal delivery refusal, not a transport acknowledgement.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct ImageRefused(pub String);

/// Collected from the addressed row and its exact ingress by the reconciler.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ImageReference {
    pub artifact: Uuid,
    pub binding: String,
    pub request: String,
    pub origin_event: String,
    pub route: Uuid,
}

/// Operator-owned state, not an agent configuration field.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MatrixImageConfig {
    pub handoff_dir: PathBuf,
    /// Absolute path to the approved generator. Only the executor sets this.
    pub generator: Option<PathBuf>,
}

#[cfg(unix)]
mod local {
    use super::{ImageReference, ImageRefused};
    use anyhow::{Context, ensure};
    use chrono::{DateTime, TimeDelta, Utc};
    use serde::{Deserialize, Serialize};
    use std::fs::{self, File, OpenOptions};
    use std::io::{self, BufRead, BufReader, Read, Write};
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::time::Duration;
    use uuid::Uuid;

    const MAX_BYTES: usize = 8 * 1024 * 1024;
    const MAX_HEADER: usize = 8192;
    const MAX_FILES: usize = 64;
    const LIFETIME: TimeDelta = TimeDelta::minutes(10);

    #[derive(Debug, Serialize, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Header {
        reference: ImageReference,
        expires: DateTime<Utc>,
        digest: String,
    }

    fn private(meta: &fs::Metadata, mode: u32) -> bool {
        // SAFETY: geteuid has no arguments or memory contract.
        meta.uid() == unsafe { libc::geteuid() } && meta.mode() & 0o7777 == mode
    }

    fn private_file(path: &Path) -> anyhow::Result<File> {
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)?;
        check_file(file)
    }

    fn check_file(file: File) -> anyhow::Result<File> {
        let meta = file.metadata()?;
        ensure!(
            meta.is_file() && private(&meta, 0o600) && meta.nlink() == 1,
            "image handoff requires a private regular file"
        );
        Ok(file)
    }

    pub struct Png {
        pub bytes: Vec<u8>,
        pub width: u32,
        pub height: u32,
        expires: DateTime<Utc>,
    }

    impl Png {
        pub fn is_fresh(&self) -> bool {
            Utc::now() < self.expires
        }
    }

    fn read_png(reader: impl Read, expires: DateTime<Utc>) -> anyhow::Result<Png> {
        let mut bytes = Vec::new();
        reader.take(MAX_BYTES as u64 + 1).read_to_end(&mut bytes)?;
        ensure!(
            bytes.len() >= 33
                && bytes.len() <= MAX_BYTES
                && bytes.starts_with(b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR"),
            "invalid or oversized PNG"
        );
        let width = u32::from_be_bytes(bytes[16..20].try_into()?);
        let height = u32::from_be_bytes(bytes[20..24].try_into()?);
        ensure!(
            (1..=4096).contains(&width) && (1..=4096).contains(&height),
            "invalid PNG dimensions"
        );
        Ok(Png {
            bytes,
            width,
            height,
            expires,
        })
    }

    /// The generator receives an empty private output directory for this call.
    /// Its exit status and only newly created PNG count, not anything printed.
    pub(crate) fn generator_output(dir: &Path) -> anyhow::Result<Vec<u8>> {
        let mut files = fs::read_dir(dir)?;
        let file = files.next().context("generator wrote no PNG")??;
        ensure!(
            files.next().is_none() && file.path().extension().is_some_and(|ext| ext == "png"),
            "generator must write exactly one PNG"
        );
        Ok(read_png(private_file(&file.path())?, Utc::now())?.bytes)
    }

    fn classify_resolve_error(error: anyhow::Error) -> anyhow::Error {
        // Retry temporary I/O failures, not missing files, unsafe file types,
        // permission failures, or records that fail validation.
        if error.downcast_ref::<io::Error>().is_some_and(|err| {
            matches!(
                err.kind(),
                io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
            ) || matches!(
                err.raw_os_error(),
                Some(libc::EIO | libc::ESTALE | libc::EMFILE | libc::ENFILE)
            )
        }) {
            error
        } else {
            ImageRefused(format!("local PNG unavailable or mismatched: {error:#}")).into()
        }
    }

    #[cfg(test)]
    #[test]
    fn temporary_handoff_io_stays_retryable_through_context() {
        let error = anyhow::Error::new(io::Error::from_raw_os_error(libc::EMFILE))
            .context("image handoff directory unavailable");
        let classified = classify_resolve_error(error);
        assert_eq!(
            classified
                .downcast_ref::<io::Error>()
                .unwrap()
                .raw_os_error(),
            Some(libc::EMFILE)
        );
        assert!(!classified.is::<ImageRefused>());
    }

    /// Dedicated pre-created directory; ancestors are under operator control.
    /// Only flat UUID filenames are opened, always without following symlinks.
    #[derive(Debug, Clone)]
    pub struct ImageHandoff {
        path: PathBuf,
        dir: Arc<File>,
    }

    impl ImageHandoff {
        pub fn open(path: PathBuf) -> anyhow::Result<Self> {
            ensure!(
                path.is_absolute(),
                "matrix_image.handoff_dir must be absolute"
            );
            let dir = OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
                .open(&path)
                .context("image handoff directory unavailable")?;
            ensure!(
                private(&dir.metadata()?, 0o700),
                "image handoff directory must be owned by this user and mode 0700"
            );
            Ok(Self {
                path,
                dir: Arc::new(dir),
            })
        }

        pub(crate) fn check_dir(&self) -> anyhow::Result<()> {
            let meta =
                fs::symlink_metadata(&self.path).context("image handoff directory unavailable")?;
            let opened = self.dir.metadata()?;
            ensure!(
                meta.is_dir()
                    && private(&meta, 0o700)
                    && meta.dev() == opened.dev()
                    && meta.ino() == opened.ino(),
                "image handoff directory changed"
            );
            Ok(())
        }

        pub(crate) fn stage(&self, reference: &ImageReference, bytes: &[u8]) -> anyhow::Result<()> {
            self.check_dir()?;
            // Retain through the retry window. Reap only our UUID records; if
            // the dedicated directory is full, refuse instead of growing it.
            let mut active = 0;
            for (index, file) in fs::read_dir(&self.path)?.take(MAX_FILES + 1).enumerate() {
                ensure!(index < MAX_FILES, "image handoff directory is full");
                let file = file?;
                if file
                    .file_name()
                    .to_str()
                    .and_then(|s| Uuid::parse_str(s).ok())
                    .is_some()
                    && file.file_type()?.is_file()
                    && file.metadata()?.modified()?.elapsed().unwrap_or_default()
                        >= Duration::from_secs(600)
                {
                    match fs::remove_file(file.path()) {
                        Ok(()) => continue,
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                        Err(e) => return Err(e.into()),
                    }
                }
                active += 1;
            }
            ensure!(active < MAX_FILES, "image handoff directory is full");
            let mut file = tempfile::NamedTempFile::new_in(&self.path)?;
            let header = Header {
                reference: reference.clone(),
                expires: Utc::now() + LIFETIME,
                digest: blake3::hash(bytes).to_hex().to_string(),
            };
            let header = serde_json::to_vec(&header)?;
            ensure!(
                header.len() < MAX_HEADER,
                "image handoff routing metadata is too large"
            );
            file.write_all(&header)?;
            file.write_all(b"\n")?;
            file.write_all(bytes)?;
            file.persist_noclobber(self.path.join(reference.artifact.to_string()))?;
            Ok(())
        }

        /// An unavailable or invalid record is an [`ImageRefused`]; temporary
        /// I/O errors retain their original type for delivery retry.
        pub fn resolve(&self, expected: &ImageReference) -> anyhow::Result<Png> {
            self.read_record(expected).map_err(classify_resolve_error)
        }

        fn read_record(&self, expected: &ImageReference) -> anyhow::Result<Png> {
            self.check_dir()?;
            let name = std::ffi::CString::new(expected.artifact.to_string())?;
            // SAFETY: the directory descriptor lives in self, the UUID is a
            // single NUL-terminated component, and no mode arg is needed.
            let fd = unsafe {
                libc::openat(
                    self.dir.as_raw_fd(),
                    name.as_ptr(),
                    libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
                )
            };
            if fd < 0 {
                return Err(io::Error::last_os_error().into());
            }
            // SAFETY: successful openat returns an owned descriptor.
            let mut reader = BufReader::new(check_file(unsafe { File::from_raw_fd(fd) })?);
            let mut line = Vec::new();
            reader
                .by_ref()
                .take(MAX_HEADER as u64)
                .read_until(b'\n', &mut line)?;
            ensure!(line.ends_with(b"\n"), "invalid image handoff header");
            let header: Header = serde_json::from_slice(&line)?;
            ensure!(
                &header.reference == expected,
                "image handoff does not match this turn and binding"
            );
            let now = Utc::now();
            ensure!(
                header.expires > now && header.expires <= now + LIFETIME,
                "image handoff expired or invalid"
            );
            let png = read_png(reader, header.expires)?;
            ensure!(
                blake3::hash(&png.bytes).to_hex().as_str() == header.digest,
                "image handoff content changed"
            );
            Ok(png)
        }
    }
}

#[cfg(unix)]
pub(crate) use local::generator_output;
#[cfg(unix)]
pub use local::{ImageHandoff, Png};

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::{PermissionsExt, symlink};

    // A small fixture reaching the file boundary; end-to-end checks compare
    // actual decodable PNG bytes received over the encrypted transport.
    const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0\0\x01\0\0\0\x01\x08\x02\0\0\0\0\0\0\0";

    #[test]
    fn handoff_resolves_only_the_staged_turn_binding_and_regular_file() {
        let dir = tempfile::tempdir().unwrap();
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let store = ImageHandoff::open(dir.path().to_owned()).unwrap();
        let route = ImageRoute::new().unwrap();
        let request = ImageReference {
            artifact: Uuid::new_v4(),
            binding: "matrix-login-thread-session".into(),
            request: "turn-1".into(),
            origin_event: "$event".into(),
            route: route.stamp("$event"),
        };
        let assert_refused = |reference: &ImageReference| {
            let error = store.resolve(reference).err().expect("must not resolve");
            assert!(
                error.is::<ImageRefused>(),
                "expected refusal, got {error:#}"
            );
        };
        assert_refused(&request); // no registration
        store.stage(&request, PNG).unwrap();
        assert_eq!(store.resolve(&request).unwrap().bytes, PNG);
        for wrong in [
            ImageReference {
                request: "turn-2".into(),
                ..request.clone()
            },
            ImageReference {
                binding: "same-login-sibling-thread-other-session".into(),
                ..request.clone()
            },
            ImageReference {
                route: ImageRoute::new().unwrap().stamp("$event"),
                ..request.clone()
            },
            ImageReference {
                route: route.stamp("$other-event"),
                ..request.clone()
            },
        ] {
            assert_refused(&wrong);
        }
        let staged = dir.path().join(request.artifact.to_string());
        let alias = dir.path().join("other");
        fs::rename(&staged, &alias).unwrap();
        symlink(&alias, &staged).unwrap();
        assert_refused(&request); // symlink
        fs::remove_file(&staged).unwrap();
        fs::hard_link(&alias, &staged).unwrap();
        assert_refused(&request); // hard link
        fs::remove_file(&alias).unwrap();

        let record = fs::read(&staged).unwrap();
        let header_end = record.iter().position(|&byte| byte == b'\n').unwrap();
        let mut header: serde_json::Value = serde_json::from_slice(&record[..header_end]).unwrap();
        header["expires"] = serde_json::json!("2000-01-01T00:00:00Z");
        let mut expired = serde_json::to_vec(&header).unwrap();
        expired.extend_from_slice(&record[header_end..]);
        fs::write(&staged, expired).unwrap();
        assert_refused(&request);
    }
}
