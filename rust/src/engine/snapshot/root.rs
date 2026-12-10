use anyhow::{Context, Result, ensure};
use std::fs::{self, DirBuilder, File, OpenOptions, Permissions};
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::Path;

const MAX_PATH: usize = 4096;
const DIRECTORY: u16 = 1 << 15;

const MAX_ROOT_ENTRIES: u64 = 16_384;
const MAX_ROOT_BYTES: u64 = 256 * 1024 * 1024;

struct Budget {
    entries: u64,
    bytes: u64,
}

impl Budget {
    fn new() -> Self {
        Self {
            entries: MAX_ROOT_ENTRIES,
            bytes: MAX_ROOT_BYTES,
        }
    }

    fn entry(&mut self) -> Result<()> {
        self.entries = self
            .entries
            .checked_sub(1)
            .context("too many checkpoint root entries")?;
        Ok(())
    }

    fn file(&mut self, size: u64) -> Result<()> {
        self.bytes = self
            .bytes
            .checked_sub(size)
            .context("checkpoint root exceeds its byte limit")?;
        Ok(())
    }
}

enum Entry {
    Directory,
    File { input: File, size: u64 },
}

fn walk(root: &Path, mut visit: impl FnMut(&Path, u16, Entry) -> Result<()>) -> Result<()> {
    let metadata = root.symlink_metadata()?;
    ensure!(
        metadata.is_dir() && metadata.mode() & 0o7777 == 0o700,
        "invalid checkpoint root directory"
    );
    let mut directories = vec![root.to_owned()];
    let mut budget = Budget::new();
    while let Some(directory) = directories.pop() {
        for entry in fs::read_dir(directory)? {
            budget.entry()?;
            let entry = entry?;
            let path = entry.path();
            let relative = path.strip_prefix(root)?;
            validate_path(relative.as_os_str().as_bytes())?;
            let kind = entry.file_type()?;
            if kind.is_dir() {
                let mode = (path.symlink_metadata()?.mode() & 0o7777) as u16;
                validate_mode(mode | DIRECTORY)?;
                visit(relative, mode, Entry::Directory)?;
                directories.push(path);
            } else {
                ensure!(
                    kind.is_file(),
                    "checkpoint root contains a link or special file"
                );
                let input = OpenOptions::new()
                    .read(true)
                    .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                    .open(&path)?;
                let metadata = input.metadata()?;
                ensure!(
                    metadata.is_file() && metadata.nlink() == 1,
                    "invalid checkpoint root file"
                );
                let mode = (metadata.mode() & 0o7777) as u16;
                validate_mode(mode)?;
                let size = metadata.len();
                budget.file(size)?;
                visit(relative, mode, Entry::File { input, size })?;
            }
        }
    }
    Ok(())
}

pub(crate) fn copy(source: &Path, root: &Path) -> Result<()> {
    make_directory(root, 0o700)?;
    walk(source, |relative, mode, entry| {
        let path = root.join(relative);
        match entry {
            Entry::Directory => make_directory(&path, mode.into()),
            Entry::File { mut input, size } => {
                extract_file(&path, mode, &mut input, size)?;
                ensure!(
                    input.read(&mut [0])? == 0,
                    "checkpoint root file grew while copying"
                );
                Ok(())
            }
        }
    })
}

pub(super) fn write(root: &Path, output: &mut impl Write) -> Result<()> {
    walk(root, |relative, mode, entry| {
        let name = relative.as_os_str().as_bytes();
        let flags = if matches!(entry, Entry::Directory) {
            DIRECTORY
        } else {
            0
        };
        output.write_all(&(name.len() as u16).to_le_bytes())?;
        output.write_all(&(flags | mode).to_le_bytes())?;
        output.write_all(name)?;
        if let Entry::File { input, size } = entry {
            output.write_all(&size.to_le_bytes())?;
            transfer(input, output, size)?;
        }
        Ok(())
    })?;
    output.write_all(&[0, 0])?;
    Ok(())
}

pub(super) fn read(root: &Path, input: &mut impl Read) -> Result<()> {
    make_directory(root, 0o700)?;
    let mut budget = Budget::new();

    loop {
        let length = u16::from_le_bytes(super::read_array(input)?) as usize;
        if length == 0 {
            break;
        }
        budget.entry()?;
        ensure!(length <= MAX_PATH, "checkpoint root path exceeds the limit");
        let mode = u16::from_le_bytes(super::read_array(input)?);
        validate_mode(mode)?;
        let mut name = [0; MAX_PATH];
        input.read_exact(&mut name[..length])?;
        validate_path(&name[..length])?;
        let path = root.join(std::ffi::OsStr::from_bytes(&name[..length]));
        if mode & DIRECTORY != 0 {
            make_directory(&path, u32::from(mode & 0o777))?;
        } else {
            let size = u64::from_le_bytes(super::read_array(input)?);
            budget.file(size)?;
            extract_file(&path, mode, input, size)?;
        }
    }
    Ok(())
}

fn validate_mode(mode: u16) -> Result<()> {
    let required = if mode & DIRECTORY != 0 { 0o700 } else { 0o600 };
    ensure!(
        mode & !(DIRECTORY | 0o777) == 0 && mode & required == required,
        "invalid checkpoint root mode"
    );
    Ok(())
}

fn extract_file(path: &Path, mode: u16, input: &mut impl Read, size: u64) -> Result<()> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    transfer(input, &mut file, size)?;
    file.set_permissions(Permissions::from_mode(mode.into()))?;
    Ok(())
}

fn transfer(input: impl Read, output: &mut impl Write, size: u64) -> Result<()> {
    ensure!(
        io::copy(&mut input.take(size), output)? == size,
        "truncated checkpoint root file"
    );
    Ok(())
}

fn validate_path(name: &[u8]) -> Result<()> {
    ensure!(
        !name.is_empty()
            && name.len() <= MAX_PATH
            && !name.contains(&0)
            && name
                .split(|byte| *byte == b'/')
                .all(|part| { !part.is_empty() && part != b"." && part != b".." }),
        "invalid checkpoint root path"
    );
    Ok(())
}

fn make_directory(path: &Path, mode: u32) -> Result<()> {
    DirBuilder::new().mode(0o700).create(path)?;
    fs::set_permissions(path, Permissions::from_mode(mode))?;
    Ok(())
}

#[test]
fn archive_paths_cannot_escape_or_replace_existing_entries() {
    let parent = tempfile::tempdir().unwrap();
    for name in [
        b"../outside".as_slice(),
        b"/absolute",
        b"new/../outside",
        b"double//slash",
        b"nul\0byte",
    ] {
        let root = parent.path().join("root");
        let mut entry = Vec::new();
        entry.extend_from_slice(&(name.len() as u16).to_le_bytes());
        entry.extend_from_slice(&(DIRECTORY | 0o700).to_le_bytes());
        entry.extend_from_slice(name);
        entry.extend_from_slice(&[0, 0]);
        assert!(read(&root, &mut entry.as_slice()).is_err());
        assert_eq!(fs::read_dir(&root).unwrap().count(), 0);
        fs::remove_dir(root).unwrap();
    }

    let root = parent.path().join("root");
    let [low, high] = (DIRECTORY | 0o700).to_le_bytes();
    let entry = [1, 0, low, high, b'x'];
    let data = [entry.as_slice(), entry.as_slice(), &[0, 0]].concat();
    assert!(read(&root, &mut data.as_slice()).is_err());
    assert!(root.join("x").is_dir());
    assert!(!parent.path().join("outside").exists());
}

#[test]
fn capture_and_restore_preserve_root_modes() {
    let base = tempfile::tempdir().unwrap();
    let source = base.path().join("source");
    make_directory(&source, 0o700).unwrap();
    make_directory(&source.join("dir"), 0o751).unwrap();
    fs::write(source.join("dir/file"), b"checkpointed contents").unwrap();
    fs::set_permissions(source.join("dir/file"), Permissions::from_mode(0o640)).unwrap();

    let captured = base.path().join("captured");
    copy(&source, &captured).unwrap();
    let mut archive = Vec::new();
    write(&captured, &mut archive).unwrap();
    let restored = base.path().join("restored");
    read(&restored, &mut archive.as_slice()).unwrap();

    assert_eq!(
        fs::metadata(restored.join("dir")).unwrap().mode() & 0o777,
        0o751
    );
    assert_eq!(
        fs::metadata(restored.join("dir/file")).unwrap().mode() & 0o777,
        0o640
    );
    assert_eq!(
        fs::read(restored.join("dir/file")).unwrap(),
        b"checkpointed contents"
    );
}
