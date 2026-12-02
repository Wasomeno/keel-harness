use std::fs::{self, File, OpenOptions};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use crate::error::OptMemError;

/// Ensures `dir` exists as a real directory (following a symlinked parent dir
/// like `/tmp` -> `/private/tmp`, while rejecting non-directory targets) with
/// owner-only mode `0o700` on Unix when created/owned.
pub(crate) fn ensure_dir(dir: &Path) -> Result<(), OptMemError> {
    match fs::symlink_metadata(dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                let followed = fs::metadata(dir).map_err(|source| OptMemError::Io {
                    path: dir.to_path_buf(),
                    source,
                })?;
                if !followed.is_dir() {
                    return Err(OptMemError::NotADirectory(dir.to_path_buf()));
                }
                return Ok(());
            }
            if !meta.is_dir() {
                return Err(OptMemError::NotADirectory(dir.to_path_buf()));
            }
            tighten_dir_permissions(dir)?;
            Ok(())
        }
        Err(err) if err.kind() == ErrorKind::NotFound => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                fs::DirBuilder::new()
                    .recursive(true)
                    .mode(0o700)
                    .create(dir)
                    .map_err(|source| OptMemError::Io {
                        path: dir.to_path_buf(),
                        source,
                    })?;
                tighten_dir_permissions(dir)?;
            }
            #[cfg(not(unix))]
            {
                fs::create_dir_all(dir).map_err(|source| OptMemError::Io {
                    path: dir.to_path_buf(),
                    source,
                })?;
            }
            Ok(())
        }
        Err(source) => Err(OptMemError::Io {
            path: dir.to_path_buf(),
            source,
        }),
    }
}

#[cfg(unix)]
fn tighten_dir_permissions(dir: &Path) -> Result<(), OptMemError> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let mut opts = OpenOptions::new();
    opts.read(true).custom_flags(
        rustix::fs::OFlags::DIRECTORY.bits() as i32 | rustix::fs::OFlags::NOFOLLOW.bits() as i32,
    );
    let opened = opts.open(dir).map_err(|source| OptMemError::Io {
        path: dir.to_path_buf(),
        source,
    })?;
    let meta = opened.metadata().map_err(|source| OptMemError::Io {
        path: dir.to_path_buf(),
        source,
    })?;
    if meta.permissions().mode() & 0o777 != 0o700 {
        opened
            .set_permissions(fs::Permissions::from_mode(0o700))
            .map_err(|source| OptMemError::Io {
                path: dir.to_path_buf(),
                source,
            })?;
    }
    Ok(())
}

#[cfg(not(unix))]
fn tighten_dir_permissions(_dir: &Path) -> Result<(), OptMemError> {
    Ok(())
}

/// Opens a regular file without following symlinks.
pub(crate) fn open_no_follow(
    path: &Path,
    read: bool,
    write: bool,
    append: bool,
    create: bool,
) -> Result<File, OptMemError> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err(OptMemError::Symlink(path.to_path_buf()));
        }
        Ok(meta) if !meta.is_file() => {
            return Err(OptMemError::NotAFile(path.to_path_buf()));
        }
        Ok(_) => {}
        Err(err) if create && err.kind() == ErrorKind::NotFound => {}
        Err(source) => {
            return Err(OptMemError::Io {
                path: path.to_path_buf(),
                source,
            });
        }
    }

    let mut opts = OpenOptions::new();
    opts.read(read).write(write).append(append).create(create);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        if create {
            opts.mode(0o600);
        }
        opts.custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32);
    }
    let file = opts.open(path).map_err(|source| {
        #[cfg(unix)]
        if source.raw_os_error() == Some(rustix::io::Errno::LOOP.raw_os_error()) {
            return OptMemError::Symlink(path.to_path_buf());
        }
        OptMemError::Io {
            path: path.to_path_buf(),
            source,
        }
    })?;
    let meta = file.metadata().map_err(|source| OptMemError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    if !meta.is_file() {
        return Err(OptMemError::NotAFile(path.to_path_buf()));
    }
    Ok(file)
}

/// Drops a partial trailing record left by an interrupted write so subsequent
/// fixed-width appends stay aligned. Callers must hold the store lock.
pub(crate) fn repair_fixed_width(path: &Path, rec_size: usize) -> Result<u64, OptMemError> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err(OptMemError::Symlink(path.to_path_buf()));
        }
        Ok(meta) if !meta.is_file() => return Err(OptMemError::NotAFile(path.to_path_buf())),
        Ok(_) => {}
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(0),
        Err(source) => {
            return Err(OptMemError::Io {
                path: path.to_path_buf(),
                source,
            });
        }
    }

    let file = open_no_follow(path, true, true, false, false)?;
    let len = file
        .metadata()
        .map_err(|source| OptMemError::Io {
            path: path.to_path_buf(),
            source,
        })?
        .len();
    let rem = len % (rec_size as u64);
    let aligned = len - rem;
    if rem != 0 {
        file.set_len(aligned).map_err(|source| OptMemError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        file.sync_all().map_err(|source| OptMemError::Io {
            path: path.to_path_buf(),
            source,
        })?;
    }
    Ok(aligned / (rec_size as u64))
}

/// Advisory cross-process file lock held alongside the store's in-process mutex.
pub(crate) struct FileLock {
    #[cfg(unix)]
    _file: File,
    #[cfg(not(unix))]
    path: PathBuf,
    #[cfg(not(unix))]
    _file: File,
}

impl FileLock {
    pub(crate) fn acquire(dir: &Path) -> Result<Self, OptMemError> {
        let lock_path = dir.join(".lock");
        #[cfg(unix)]
        {
            let file = open_no_follow(&lock_path, true, true, true, true)?;
            rustix::fs::flock(&file, rustix::fs::FlockOperation::LockExclusive).map_err(|err| {
                OptMemError::Io {
                    path: lock_path,
                    source: std::io::Error::from_raw_os_error(err.raw_os_error()),
                }
            })?;
            Ok(Self { _file: file })
        }
        #[cfg(not(unix))]
        {
            use std::time::{Duration, Instant};
            let deadline = Instant::now() + Duration::from_secs(30);
            loop {
                match OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&lock_path)
                {
                    Ok(file) => {
                        return Ok(Self {
                            path: lock_path,
                            _file: file,
                        });
                    }
                    Err(err) if err.kind() == ErrorKind::AlreadyExists => {
                        if Instant::now() >= deadline {
                            return Err(OptMemError::Io {
                                path: lock_path,
                                source: err,
                            });
                        }
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(source) => {
                        return Err(OptMemError::Io {
                            path: lock_path,
                            source,
                        });
                    }
                }
            }
        }
    }
}

#[cfg(not(unix))]
impl Drop for FileLock {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

#[allow(dead_code)]
fn _assert_pathbuf_used(_p: PathBuf) {}
