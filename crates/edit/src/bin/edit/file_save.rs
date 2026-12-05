use std::fs::{self, File, Metadata, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::SystemTime;

use edit::sys;

use crate::apperr;

#[derive(PartialEq, Eq)]
pub struct FileVersion {
    pub id: sys::FileId,
    len: u64,
    modified: Option<SystemTime>,
}

impl FileVersion {
    pub fn from_open_file(file: &File, path: &Path) -> io::Result<Self> {
        Ok(Self::new(sys::file_id(Some(file), path)?, &file.metadata()?))
    }

    fn inspect(path: &Path) -> io::Result<Self> {
        Ok(Self::new(sys::file_id(None, path)?, &fs::metadata(path)?))
    }

    fn new(id: sys::FileId, metadata: &Metadata) -> Self {
        Self { id, len: metadata.len(), modified: metadata.modified().ok() }
    }
}

#[derive(PartialEq, Eq)]
pub struct SaveTarget {
    pub path: PathBuf,
    pub resolved: PathBuf,
    pub version: Option<FileVersion>,
}

impl SaveTarget {
    pub fn inspect(path: &Path) -> apperr::Result<Self> {
        let resolved = resolve_target(path)?;
        let version = match fs::metadata(&resolved) {
            Ok(metadata) if metadata.is_file() => {
                Some(FileVersion::new(sys::file_id(None, &resolved)?, &metadata))
            }
            Ok(_) => return Err(io::Error::other("The destination is not a regular file").into()),
            Err(err) if err.kind() == io::ErrorKind::NotFound => None,
            Err(err) => return Err(err.into()),
        };
        Ok(Self { path: path.to_owned(), resolved, version })
    }

    pub fn write(
        &self,
        write_contents: impl FnOnce(&mut File) -> apperr::Result<()>,
    ) -> apperr::Result<FileVersion> {
        let parent = self.resolved.parent().ok_or_else(|| io::Error::other("Missing parent"))?;
        fs::create_dir_all(parent)?;

        let permissions = if self.version.is_some() {
            // Check write access without truncating the destination.
            let existing = OpenOptions::new().write(true).open(&self.resolved)?;
            Some(existing.metadata()?.permissions())
        } else {
            None
        };

        let (temporary, mut file) = create_temporary(parent, permissions.is_some())?;
        let result = (|| {
            write_contents(&mut file)?;
            if let Some(permissions) = permissions {
                file.set_permissions(permissions)?;
            }
            file.sync_all()?;
            Ok::<_, apperr::Error>(())
        })();
        drop(file);
        let result = result.and_then(|()| {
            let version = FileVersion::inspect(&temporary)?;
            #[cfg(windows)]
            let version = FileVersion {
                id: match version.id {
                    sys::FileId::Path(_) => sys::FileId::Path(self.resolved.clone()),
                    id => id,
                },
                ..version
            };

            if Self::inspect(&self.path)? != *self {
                return Err(apperr::Error::FileChanged);
            }
            if self.version.is_some() {
                fs::rename(&temporary, &self.resolved)?;
            } else {
                // Publish without clobbering a file created since the check above.
                publish_new(&temporary, &self.resolved)?;
            }
            Ok(version)
        });
        let _ = fs::remove_file(&temporary);
        result
    }
}

#[cfg(unix)]
fn publish_new(temporary: &Path, target: &Path) -> io::Result<()> {
    #[cfg(any(target_vendor = "apple", target_os = "linux"))]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;

        let source = CString::new(temporary.as_os_str().as_bytes())?;
        let destination = CString::new(target.as_os_str().as_bytes())?;
        #[cfg(target_vendor = "apple")]
        let result =
            unsafe { libc::renamex_np(source.as_ptr(), destination.as_ptr(), libc::RENAME_EXCL) };
        #[cfg(target_os = "linux")]
        let result = unsafe {
            libc::syscall(
                libc::SYS_renameat2,
                libc::AT_FDCWD,
                source.as_ptr(),
                libc::AT_FDCWD,
                destination.as_ptr(),
                libc::RENAME_NOREPLACE,
            )
        };
        if result == 0 {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        if !matches!(error.raw_os_error(), Some(libc::ENOSYS | libc::ENOTSUP | libc::EINVAL)) {
            return Err(error);
        }
    }
    fs::hard_link(temporary, target)
}

#[cfg(windows)]
fn publish_new(temporary: &Path, target: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;

    use windows_sys::Win32::Storage::FileSystem::MoveFileW;

    let source: Vec<_> = temporary.as_os_str().encode_wide().chain([0]).collect();
    let target: Vec<_> = target.as_os_str().encode_wide().chain([0]).collect();
    // MoveFileW fails if the destination already exists.
    if unsafe { MoveFileW(source.as_ptr(), target.as_ptr()) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn create_temporary(parent: &Path, replacing: bool) -> io::Result<(PathBuf, File)> {
    static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

    loop {
        let sequence = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
        let path = parent.join(format!(".rustyedit-{}-{sequence}.tmp", std::process::id()));
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        if replacing {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let _ = replacing;
        match options.open(&path) {
            Ok(file) => return Ok((path, file)),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        }
    }
}

// Resolve existing components through the filesystem. Missing components are
// retained so Save As can still create directories and follow dangling links.
pub fn resolve_target(path: &Path) -> io::Result<PathBuf> {
    fn resolve(path: &Path, links_left: usize) -> io::Result<PathBuf> {
        match fs::canonicalize(path) {
            Ok(path) => return Ok(path),
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err),
        }

        let missing = || io::Error::from(io::ErrorKind::NotFound);
        let parent = path.parent().filter(|p| !p.as_os_str().is_empty()).ok_or_else(missing)?;
        let name = path.file_name().ok_or_else(missing)?;
        match fs::symlink_metadata(path) {
            Ok(metadata) if metadata.is_symlink() => {
                if links_left == 0 {
                    return Err(io::Error::other("Too many symbolic links"));
                }
                resolve(&parent.join(fs::read_link(path)?), links_left - 1)
            }
            Ok(_) => fs::canonicalize(path),
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                Ok(resolve(parent, links_left)?.join(name))
            }
            Err(err) => Err(err),
        }
    }

    resolve(path, 40)
}

#[cfg(test)]
pub mod tests {
    use std::io::Write;

    use super::*;

    pub struct TestDir(pub PathBuf);

    impl TestDir {
        pub fn new() -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            loop {
                let n = NEXT.fetch_add(1, Ordering::Relaxed);
                let path =
                    std::env::temp_dir().join(format!("rustyedit-test-{}-{n}", std::process::id()));
                match fs::create_dir(&path) {
                    Ok(()) => return Self(path),
                    Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
                    Err(err) => panic!("Could not create test directory: {err}"),
                }
            }
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn failed_write_preserves_original_and_cleans_up() {
        let dir = TestDir::new();
        let path = dir.0.join("notes.txt");
        fs::write(&path, b"original").unwrap();

        let result = SaveTarget::inspect(&path).unwrap().write(|file| {
            file.write_all(b"partial")?;
            Err(io::Error::other("simulated write failure").into())
        });
        assert!(matches!(result, Err(apperr::Error::Io(_))));
        assert_eq!(fs::read(&path).unwrap(), b"original");
        assert_eq!(fs::read_dir(&dir.0).unwrap().count(), 1);
    }

    #[test]
    fn change_during_staging_prevents_overwrite() {
        let dir = TestDir::new();
        let path = dir.0.join("notes.txt");
        fs::write(&path, b"original").unwrap();

        let result = SaveTarget::inspect(&path).unwrap().write(|file| {
            file.write_all(b"my edit")?;
            fs::write(&path, b"external edit")?;
            Ok(())
        });
        assert!(matches!(result, Err(apperr::Error::FileChanged)));
        assert_eq!(fs::read(&path).unwrap(), b"external edit");
    }

    #[cfg(unix)]
    #[test]
    fn save_follows_symlinks_and_resolves_parent_components() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let dir = TestDir::new();
        let nested = dir.0.join("other/nested");
        fs::create_dir_all(&nested).unwrap();
        symlink(nested, dir.0.join("link")).unwrap();
        let source = dir.0.join("link/../notes.txt");
        let target = dir.0.join("other/target.txt");
        symlink("target.txt", &source).unwrap();
        fs::write(dir.0.join("notes.txt"), b"wrong file").unwrap();

        for contents in [b"new file", b"updated!"] {
            SaveTarget::inspect(&source)
                .unwrap()
                .write(|file| Ok(file.write_all(contents)?))
                .unwrap();
            assert_eq!(fs::read(&target).unwrap(), contents);
            assert_eq!(fs::read(dir.0.join("notes.txt")).unwrap(), b"wrong file");
            assert!(fs::symlink_metadata(&source).unwrap().is_symlink());
            if contents == b"updated!" {
                assert_eq!(fs::metadata(&target).unwrap().permissions().mode() & 0o777, 0o640);
            }
            fs::set_permissions(&target, fs::Permissions::from_mode(0o640)).unwrap();
        }
    }
}
