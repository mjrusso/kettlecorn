use crate::unix::open_at;
use anyhow::{Result, ensure};
use sha2::{Digest, Sha256};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

const DATA_CACHE_BYTES: u64 = 256 * 1024 * 1024;

#[derive(Clone, Copy)]
pub(crate) struct ArtifactKind {
    namespace: &'static str,
    prefix: &'static str,
    suffix: &'static str,
    checksum: Checksum,
}

impl ArtifactKind {
    pub(crate) const APPLICATION: Self = Self {
        namespace: "applications",
        prefix: "app-",
        suffix: ".bundle",
        checksum: Checksum::Inline,
    };
    pub(crate) const PACKAGE: Self = Self {
        namespace: "packages",
        prefix: "package-",
        suffix: ".tar",
        checksum: Checksum::Key,
    };

    pub(crate) fn namespace(self) -> &'static str {
        self.namespace
    }

    fn filename(self, key: &str) -> Result<String> {
        ensure!(sha256_hex(key), "invalid cache key");
        Ok(format!("{}{key}{}", self.prefix, self.suffix))
    }

    fn owns(self, filename: &str) -> bool {
        filename
            .strip_prefix(self.prefix)
            .and_then(|name| name.strip_suffix(self.suffix))
            .is_some_and(sha256_hex)
    }
}

#[derive(Clone, Copy)]
enum Checksum {
    Inline,
    Key,
}

impl Checksum {
    fn expected(self, key: &str, file: &mut File) -> Result<[u8; 32]> {
        let mut expected = [0; 32];
        match self {
            Self::Inline => file.read_exact(&mut expected)?,
            Self::Key => {
                let (pairs, _) = key.as_bytes().as_chunks::<2>();
                for (byte, pair) in expected.iter_mut().zip(pairs) {
                    *byte = u8::from_str_radix(std::str::from_utf8(pair)?, 16)?;
                }
            }
        }
        Ok(expected)
    }

    fn prefix<'a>(self, key: &str, digest: &'a sha2::digest::Output<Sha256>) -> Result<&'a [u8]> {
        match self {
            Self::Inline => Ok(digest),
            Self::Key => {
                ensure!(
                    format!("{digest:x}") == key,
                    "package does not match cache key"
                );
                Ok(&[])
            }
        }
    }
}

#[derive(Clone)]
pub(crate) struct ArtifactStore {
    directory: Arc<File>,
    kind: ArtifactKind,
}

impl ArtifactStore {
    pub(crate) fn open(path: &Path, kind: ArtifactKind) -> Result<Self> {
        Ok(Self {
            directory: Arc::new(trusted_directory(path, None)?),
            kind,
        })
    }

    pub(crate) fn read(&self, key: &str, limit: u64) -> Result<Vec<u8>> {
        let mut file = private_file(&self.directory, &self.kind.filename(key)?)?;
        let limit = limit.min(DATA_CACHE_BYTES);
        let checksum = self.kind.checksum.expected(key, &mut file)?;
        let mut bytes = Vec::new();
        file.take(limit + 1).read_to_end(&mut bytes)?;
        ensure!(bytes.len() as u64 <= limit, "cache entry too large");
        let actual = Sha256::digest(&bytes);
        ensure!(actual[..] == checksum, "corrupt cache entry");
        Ok(bytes)
    }

    pub(crate) fn write(&self, key: &str, bytes: &[u8]) -> Result<()> {
        let name = self.kind.filename(key)?;
        let digest = Sha256::digest(bytes);
        let prefix = self.kind.checksum.prefix(key, &digest)?;
        ensure!(
            (bytes.len() + prefix.len()) as u64 <= DATA_CACHE_BYTES,
            "cache entry too large"
        );
        let staged = staging_name(&name)?;
        stage(&self.directory, &staged, &[prefix, bytes])?;
        let published = (|| {
            let _lock = self.publication_lock()?;
            rename(&self.directory, &staged, &name)?;
            self.evict();
            Ok(())
        })();
        if published.is_err() {
            unlink(&self.directory, &staged);
        }
        published
    }

    // Keep publication and eviction under this lock. A sweep can otherwise
    // unlink a replacement using the old entry's size, or miss a newly
    // published entry and leave the cache over budget.
    fn publication_lock(&self) -> Result<File> {
        let name = format!("{}-publication.lock", self.kind.namespace());
        let lock = open_at(&self.directory, &name, libc::O_RDONLY | libc::O_CREAT)?;
        loop {
            if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX) } == 0 {
                return Ok(lock);
            }
            let error = std::io::Error::last_os_error();
            if error.kind() != std::io::ErrorKind::Interrupted {
                return Err(error.into());
            }
        }
    }

    fn evict(&self) {
        let directory = &self.directory;
        let mut entries = Vec::new();
        let mut size = 0u64;
        for name in names(directory) {
            if self.kind.owns(&name) {
                if let Ok(metadata) =
                    private_file(directory, &name).and_then(|file| Ok(file.metadata()?))
                {
                    size = size.saturating_add(metadata.len());
                    entries.push((metadata.modified().ok(), name, metadata.len()));
                }
            } else if staged_target(&name).is_some_and(|target| self.kind.owns(target))
                && abandoned(directory, &name)
            {
                unlink(directory, &name);
            }
        }
        entries.sort_unstable();
        for (_, name, bytes) in entries {
            if size <= DATA_CACHE_BYTES {
                break;
            }
            if unlink(directory, &name) {
                size = size.saturating_sub(bytes);
            }
        }
    }
}

pub(super) fn staged_target(name: &str) -> Option<&str> {
    let mut parts = name
        .strip_prefix('.')?
        .strip_suffix(".tmp")?
        .rsplitn(3, '.');
    let time = parts.next()?;
    let pid = parts.next()?;
    let target = parts.next()?;
    let digits = |value: &str| value.bytes().all(|byte| byte.is_ascii_digit());
    (digits(time) && time.parse::<u128>().is_ok() && digits(pid) && pid.parse::<u32>().is_ok())
        .then_some(target)
}

pub(super) fn staging_name(target: &str) -> Result<String> {
    let time = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
    Ok(format!(".{target}.{}.{time}.tmp", std::process::id()))
}

pub(crate) fn per_user_directory(namespace: &str) -> Option<PathBuf> {
    let base = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME").map(|home| {
                if cfg!(target_os = "macos") {
                    PathBuf::from(home).join("Library/Caches")
                } else {
                    PathBuf::from(home).join(".cache")
                }
            })
        });
    base.map(|base| base.join("kettlecorn").join(namespace))
}

pub(crate) fn sha256_hex(value: &str) -> bool {
    value.len() == 64 && lowercase_hex(value)
}

pub(super) fn lowercase_hex(value: &str) -> bool {
    value
        .bytes()
        .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
}

pub(super) fn trusted_directory(path: &Path, guest_root: Option<&Path>) -> Result<File> {
    let guest_root = guest_root.map(Path::canonicalize).transpose()?;
    if let Some(root) = &guest_root {
        let ancestor = path
            .ancestors()
            .find(|path| path.exists())
            .ok_or_else(|| anyhow::anyhow!("cache has no existing parent"))?;
        anyhow::ensure!(
            !ancestor.canonicalize()?.starts_with(root),
            "cache is guest-writable"
        );
    }
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)?;
    if let Some(root) = &guest_root {
        anyhow::ensure!(
            !path.canonicalize()?.starts_with(root),
            "cache is guest-writable"
        );
    }
    let directory = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)?;
    check_private(&directory.metadata()?)?;
    Ok(directory)
}

fn check_private(metadata: &fs::Metadata) -> Result<()> {
    anyhow::ensure!(
        metadata.uid() == unsafe { libc::geteuid() } && metadata.mode() & 0o077 == 0,
        "cache must be private and owned by the current user"
    );
    Ok(())
}

pub(super) fn private_file(directory: &File, name: &str) -> Result<File> {
    let file = open_at(directory, name, libc::O_RDONLY | libc::O_NONBLOCK)?;
    let metadata = file.metadata()?;
    check_private(&metadata)?;
    anyhow::ensure!(metadata.is_file(), "invalid cache file");
    Ok(file)
}

pub(super) fn stage(directory: &File, name: &str, contents: &[&[u8]]) -> Result<()> {
    let mut file = open_at(
        directory,
        name,
        libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL,
    )?;
    let result = contents
        .iter()
        .try_for_each(|bytes| file.write_all(bytes))
        .and_then(|()| file.sync_all());
    if result.is_err() {
        unlink(directory, name);
    }
    result.map_err(Into::into)
}

pub(super) fn rename(directory: &File, from: &str, to: &str) -> Result<()> {
    let from = std::ffi::CString::new(from)?;
    let to = std::ffi::CString::new(to)?;
    let renamed = unsafe {
        libc::renameat(
            directory.as_raw_fd(),
            from.as_ptr(),
            directory.as_raw_fd(),
            to.as_ptr(),
        )
    };
    anyhow::ensure!(renamed == 0, "cache publication failed");
    Ok(())
}

/// Lists entries through the open descriptor, even if the directory is moved.
pub(super) fn names(directory: &File) -> Vec<String> {
    let duplicate = unsafe { libc::dup(directory.as_raw_fd()) };
    if duplicate < 0 {
        return Vec::new();
    }
    let dir = unsafe { libc::fdopendir(duplicate) };
    if dir.is_null() {
        unsafe {
            libc::close(duplicate);
        }
        return Vec::new();
    }
    unsafe {
        libc::rewinddir(dir);
    }
    let mut names = Vec::new();
    loop {
        let entry = unsafe { libc::readdir(dir) };
        if entry.is_null() {
            break;
        }
        names.push(
            unsafe { std::ffi::CStr::from_ptr((*entry).d_name.as_ptr()) }
                .to_string_lossy()
                .into_owned(),
        );
    }
    unsafe {
        libc::closedir(dir);
    }
    names
}

const ABANDONED_STAGING: std::time::Duration = std::time::Duration::from_secs(3600);

pub(super) fn abandoned(directory: &File, name: &str) -> bool {
    private_file(directory, name)
        .and_then(|file| Ok(file.metadata()?.modified()?))
        .ok()
        .and_then(|modified| modified.elapsed().ok())
        .is_some_and(|age| age > ABANDONED_STAGING)
}

pub(super) fn unlink(directory: &File, name: &str) -> bool {
    std::ffi::CString::new(name)
        .is_ok_and(|name| unsafe { libc::unlinkat(directory.as_raw_fd(), name.as_ptr(), 0) } == 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_writer_cannot_replace_an_entry_during_eviction() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("cache");
        let store = ArtifactStore::open(&path, ArtifactKind::APPLICATION).unwrap();
        let key = "a".repeat(64);
        store.write(&key, b"original").unwrap();

        std::thread::scope(|scope| {
            let sweep = store.publication_lock().unwrap();
            let writer = scope.spawn(|| store.write(&key, b"replacement").unwrap());
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            let staged = loop {
                if names(&store.directory)
                    .iter()
                    .any(|name| staged_target(name).is_some())
                {
                    break true;
                }
                if writer.is_finished() || std::time::Instant::now() >= deadline {
                    break false;
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            };
            let during_sweep = store.read(&key, 32);
            drop(sweep);
            writer.join().unwrap();
            assert!(staged);
            assert_eq!(during_sweep.unwrap(), b"original");
        });
        assert_eq!(store.read(&key, 32).unwrap(), b"replacement");
    }

    #[test]
    fn eviction_removes_only_owned_staging_files() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("cache");
        let store = ArtifactStore::open(&path, ArtifactKind::PACKAGE).unwrap();
        let staged = format!(".package-{}.tar.123.456.tmp", "a".repeat(64));
        let unrelated = [
            "decimal-2.3.0.tar",
            ".download.123.456.tmp",
            "package-bad.tar",
        ];
        for name in unrelated.iter().copied().chain([staged.as_str()]) {
            let file = open_at(&store.directory, name, libc::O_CREAT | libc::O_WRONLY).unwrap();
            file.set_modified(UNIX_EPOCH).unwrap();
        }
        store.evict();
        for name in unrelated {
            assert!(path.join(name).is_file(), "{name}");
        }
        assert!(!path.join(staged).exists());
    }
}
