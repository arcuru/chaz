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
    use std::io::{self, BufRead, BufReader, Cursor, Read, Write};
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::time::Duration;
    use uuid::Uuid;

    const MAX_BYTES: usize = 8 * 1024 * 1024;
    const MAX_DIMENSION: u32 = 4096;
    const MAX_HEADER: usize = 8192;
    const MAX_FILES: usize = 64;
    const MAX_SCAN: usize = MAX_FILES * 2;
    const TEMP_PREFIX: &str = ".chaz-png-stage-";
    const TTL: Duration = Duration::from_secs(600);
    const LIFETIME: TimeDelta = TimeDelta::seconds(TTL.as_secs() as i64);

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
        ensure!(bytes.len() <= MAX_BYTES, "oversized PNG");
        let mut input = Cursor::new(bytes.as_slice());
        let mut options = png::DecodeOptions::default();
        options.set_ignore_checksums(false);
        options.set_skip_ancillary_crc_failures(false);
        options.set_ignore_text_chunk(true);
        options.set_ignore_iccp_chunk(true);
        let mut decoder = png::Decoder::new_with_options(&mut input, options);
        decoder.set_limits(png::Limits { bytes: MAX_BYTES });
        let (width, height) = decoder.read_header_info()?.size();
        ensure!(
            (1..=MAX_DIMENSION).contains(&width) && (1..=MAX_DIMENSION).contains(&height),
            "invalid PNG dimensions"
        );
        let mut reader = decoder.read_info()?;
        ensure!(
            reader.info().animation_control.is_none(),
            "expected a still PNG"
        );
        // Decode all rows, including Adam7 passes, without keeping a pixel buffer.
        while reader.next_row()?.is_some() {}
        reader.finish()?;
        ensure!(
            input.position() == bytes.len() as u64,
            "trailing data after PNG end"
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

    fn read_header(reader: &mut impl BufRead) -> anyhow::Result<Header> {
        let mut line = Vec::new();
        reader
            .take(MAX_HEADER as u64)
            .read_until(b'\n', &mut line)?;
        ensure!(line.ends_with(b"\n"), "invalid image handoff header");
        Ok(serde_json::from_slice(&line)?)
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
            // Independent open file descriptions are necessary: locking self.dir
            // (or dup'ing it) would not serialize writers sharing a handle.
            let dir = OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
                .open(&self.path)?;
            dir.lock()?;
            self.check_dir()?;
            let locked = dir.metadata()?;
            let opened = self.dir.metadata()?;
            ensure!(
                locked.dev() == opened.dev() && locked.ino() == opened.ino(),
                "image handoff directory changed"
            );
            // Count everything, but reap only our private UUID records and
            // crash temps. Bound the scan even in an overfilled directory.
            let mut active = 0;
            for (index, file) in fs::read_dir(&self.path)?.enumerate() {
                ensure!(index < MAX_SCAN, "image handoff directory is full");
                let file = file?;
                active += 1;
                let name = file.file_name();
                if let Some(name) = name.to_str() {
                    let temp = name.strip_prefix(TEMP_PREFIX);
                    let id = temp.unwrap_or(name);
                    let Ok(artifact) = Uuid::parse_str(id) else {
                        continue;
                    };
                    let meta = file.metadata()?;
                    // On platforms where noclobber uses link+unlink, a crash
                    // between the two can leave the temp as a second link.
                    if artifact.to_string() == id
                        && meta.is_file()
                        && private(&meta, 0o600)
                        && meta.modified()?.elapsed().unwrap_or_default() >= TTL
                        && if temp.is_some() {
                            artifact.get_version_num() == 4
                        } else {
                            // A bare UUID name alone is not proof of ownership.
                            private_file(&file.path())
                                .and_then(|file| read_header(&mut BufReader::new(file)))
                                .is_ok_and(|header| {
                                    header.reference.artifact == artifact
                                        && header.expires <= Utc::now()
                                })
                        }
                    {
                        fs::remove_file(file.path())?;
                        active -= 1;
                    }
                }
            }
            ensure!(active < MAX_FILES, "image handoff directory is full");
            let mut file = tempfile::Builder::new()
                .prefix(&format!("{TEMP_PREFIX}{}", Uuid::new_v4()))
                .rand_bytes(0)
                .tempfile_in(&self.path)?;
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
            let header = read_header(&mut reader)?;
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
    use base64::Engine as _;
    use std::fs;
    use std::os::unix::fs::{PermissionsExt, symlink};

    fn png() -> Vec<u8> {
        base64::engine::general_purpose::STANDARD
            .decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGOQWd0HAAI8AVbKoST0AAAAAElFTkSuQmCC")
            .unwrap()
    }

    fn handoff() -> (tempfile::TempDir, ImageHandoff) {
        let dir = tempfile::tempdir().unwrap();
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let store = ImageHandoff::open(dir.path().to_owned()).unwrap();
        (dir, store)
    }

    fn reference() -> ImageReference {
        ImageReference {
            artifact: Uuid::new_v4(),
            binding: "matrix-login-thread-session".into(),
            request: "turn-1".into(),
            origin_event: "$event".into(),
            route: ImageRoute::new().unwrap().stamp("$event"),
        }
    }

    #[test]
    fn matrix_image_requires_complete_bounded_png_at_both_boundaries() {
        let (_dir, store) = handoff();
        let output = tempfile::tempdir().unwrap();
        let path = output.path().join("fixture.png");
        fs::File::create(&path).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        let png = png();
        fs::write(&path, &png).unwrap();
        assert_eq!(generator_output(output.path()).unwrap(), png);
        let mut corrupt = png.clone();
        corrupt[43] ^= 1; // IDAT data, with its original CRC
        let mut trailing = png.clone();
        trailing.push(0);
        let mut wide = Vec::new();
        png::Encoder::new(&mut wide, 4097, 1)
            .write_header()
            .unwrap()
            .write_image_data(&[0; 4097])
            .unwrap();
        for (invalid, error) in [
            (&png[..33], None),             // IHDR only
            (&png[..png.len() - 12], None), // all pixels, no IEND
            (&corrupt, None),
            (&trailing, Some("trailing data after PNG end")),
            (&wide, Some("invalid PNG dimensions")),
            (&vec![0; 8 * 1024 * 1024 + 1], Some("oversized PNG")),
        ] {
            fs::write(&path, invalid).unwrap();
            let failure = generator_output(output.path()).unwrap_err();
            if let Some(error) = error {
                assert!(failure.to_string().contains(error), "{failure:#}");
            }
            // Even with a correct routing header and digest, resolve must
            // refuse these bytes rather than trust the producer.
            let request = reference();
            store.stage(&request, invalid).unwrap();
            assert!(store.resolve(&request).err().unwrap().is::<ImageRefused>());
        }
    }

    #[test]
    fn matrix_image_stage_serializes_cap_and_recovers_owned_crash_temp() {
        use std::sync::Barrier;
        use std::time::{Duration, SystemTime};

        let (dir, store) = handoff();
        let png = png();
        // One slot remains. Include stale files that merely resemble our
        // names, plus a symlink with an exact name. None may be swept.
        for n in 0..60 {
            fs::write(dir.path().join(format!("unrelated-{n}")), b"").unwrap();
        }
        let unrelated = dir
            .path()
            .join(format!(".chaz-png-stage-{}-backup", Uuid::new_v4()));
        let link = dir
            .path()
            .join(format!(".chaz-png-stage-{}", Uuid::new_v4()));
        let stale = dir
            .path()
            .join(format!(".chaz-png-stage-{}", Uuid::new_v4()));
        let bare_uuid = dir.path().join(Uuid::new_v4().to_string());
        for path in [&unrelated, &stale, &bare_uuid] {
            let file = fs::File::create(path).unwrap();
            file.set_permissions(fs::Permissions::from_mode(0o600))
                .unwrap();
            file.set_modified(SystemTime::now() - Duration::from_secs(601))
                .unwrap();
        }
        symlink(&unrelated, &link).unwrap();
        let barrier = Barrier::new(8);
        let results = std::thread::scope(|scope| {
            (0..8)
                .map(|_| {
                    let second = ImageHandoff::open(dir.path().to_owned()).unwrap();
                    let (barrier, png) = (&barrier, &png);
                    scope.spawn(move || {
                        let request = reference();
                        barrier.wait();
                        second.stage(&request, png).map(|()| request)
                    })
                })
                .collect::<Vec<_>>()
                .into_iter()
                .map(|job| job.join().unwrap())
                .collect::<Vec<_>>()
        });
        let mut successes = 0;
        for result in results {
            match result {
                Ok(request) => {
                    successes += 1;
                    assert_eq!(store.resolve(&request).unwrap().bytes, png);
                }
                Err(error) => assert_eq!(error.to_string(), "image handoff directory is full"),
            }
        }
        assert_eq!(successes, 1);
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 64);
        assert!(!stale.exists());
        assert!(unrelated.is_file());
        assert!(bare_uuid.is_file());
        assert!(link.is_symlink());
    }

    #[test]
    fn handoff_resolves_only_the_staged_turn_binding_and_regular_file() {
        let (dir, store) = handoff();
        let request = reference();
        let assert_refused = |reference: &ImageReference| {
            let error = store.resolve(reference).err().expect("must not resolve");
            assert!(
                error.is::<ImageRefused>(),
                "expected refusal, got {error:#}"
            );
        };
        assert_refused(&request); // no registration
        let png = png();
        store.stage(&request, &png).unwrap();
        assert_eq!(store.resolve(&request).unwrap().bytes, png);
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
                origin_event: "$other-event".into(),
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
