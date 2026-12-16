//! Advisory lock for cooperating local frontends. Never unlink the lock file:
//! another open could then lock a different inode while a writer still holds it.

use anyhow::{Context, Result, ensure};
use std::{
    ffi::{CStr, OsStr},
    fs::{self, DirBuilder, File, OpenOptions, TryLockError},
    io,
    os::unix::{
        ffi::OsStrExt,
        fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    },
    path::{Path, PathBuf},
};

pub(super) fn directory() -> Result<PathBuf> {
    // Use the OS account home, not HOME/XDG or a configurable Chaz directory:
    // even TUI processes launched with different environments must agree.
    let uid = unsafe { libc::geteuid() };
    let mut buffer = vec![0; 16 * 1024];
    loop {
        let mut account = std::mem::MaybeUninit::<libc::passwd>::uninit();
        let mut found = std::ptr::null_mut();
        // SAFETY: all output pointers are writable, and the buffer remains
        // alive while copying the returned home path.
        let rc = unsafe {
            libc::getpwuid_r(
                uid,
                account.as_mut_ptr(),
                buffer.as_mut_ptr(),
                buffer.len(),
                &mut found,
            )
        };
        if rc == libc::ERANGE && buffer.len() < 1024 * 1024 {
            buffer.resize(buffer.len() * 2, 0);
            continue;
        }
        if rc != 0 {
            return Err(io::Error::from_raw_os_error(rc)).context("look up composer lock home");
        }
        ensure!(!found.is_null(), "composer lock account is unavailable");
        // SAFETY: a successful lookup supplies an initialized passwd with a
        // NUL-terminated pw_dir in the live buffer.
        let home = unsafe { CStr::from_ptr(account.assume_init().pw_dir) };
        let home = Path::new(OsStr::from_bytes(home.to_bytes()));
        ensure!(home.is_absolute(), "composer lock home is not absolute");
        let meta = fs::metadata(home).context("composer lock home is unavailable")?;
        ensure!(
            meta.is_dir() && meta.uid() == uid && meta.mode() & 0o022 == 0,
            "composer lock home is not protected"
        );
        return Ok(home.join(".chaz-composer-locks"));
    }
}

pub(super) fn acquire(dir: PathBuf, peer_root: &str) -> Result<File> {
    let file = open(dir, peer_root).context("composer write lock unavailable")?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(TryLockError::WouldBlock) => anyhow::bail!("composer write busy; retry shortcut"),
        Err(TryLockError::Error(error)) => Err(error).context("composer write lock unavailable"),
    }
}

fn open(dir: PathBuf, peer_root: &str) -> Result<File> {
    let uid = unsafe { libc::geteuid() };
    match DirBuilder::new().mode(0o700).create(&dir) {
        Ok(()) => (),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => (),
        Err(error) => return Err(error.into()),
    }
    let meta = fs::symlink_metadata(&dir)?;
    ensure!(
        meta.is_dir() && meta.uid() == uid && meta.mode() & 0o777 == 0o700,
        "composer lock directory is not private"
    );
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(dir.join(blake3::hash(peer_root.as_bytes()).to_hex().as_str()))?;
    let meta = file.metadata()?;
    ensure!(
        meta.is_file() && meta.uid() == uid && meta.mode() & 0o777 == 0o600 && meta.nlink() == 1,
        "composer lock file is not private"
    );
    Ok(file)
}
