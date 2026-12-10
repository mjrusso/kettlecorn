use super::store::{
    CACHE_BYTES, CacheLocation, Eviction, entry_stat, lock, lowercase_hex, names, private_file,
    remove_abandoned, rename, sha256_hex, stage, staged_target, staging_name, trim, unlink,
};
use anyhow::Result;
use sha2::{Digest, Sha256};
use std::fs::File;
use std::hash::{Hash, Hasher};
use std::io::{Read, Seek};
use std::os::fd::AsRawFd;
use std::path::Path;
use wasmtime::Engine;
use wasmtime::component::Component;

// Older launchers share this directory, sweep by suffix, and use different locks.
const COMPONENT_SUFFIX: &str = ".cwasm-v2";
const ENTRY_SUFFIX: &str = ".entry-v2";
const STAGING_SUFFIX: &str = ".tmp-v2";
const BUILD_LOCK_SHARDS: u8 = 64;
const PUBLICATION_LOCK: &str = "component-v2-publication.lock";

impl CacheLocation {
    /// Compiles the component at `source` through this cache location and
    /// returns it with the SHA-256 of the bytes it was compiled from.
    pub(crate) fn compile(
        &self,
        engine: &Engine,
        source: &Path,
        guest_root: Option<&Path>,
    ) -> Result<(Component, [u8; 32]), crate::Error> {
        let directory = self
            .open_directory("components", guest_root)
            .unwrap_or_default();
        compile(engine, source, directory).map_err(crate::Error::Preparation)
    }
}

fn compile(
    engine: &Engine,
    source: &Path,
    directory: Option<File>,
) -> Result<(Component, [u8; 32])> {
    let mut source = File::open(source)?;
    if let Some(directory) = &directory {
        let digest = sha256(&mut source)?;
        if let Some(component) = load(engine, directory, &cache_key(engine, &digest_hex(&digest))) {
            return Ok((component, digest));
        }
        source.rewind()?;
    }
    // Key the entry by the bytes compiled: the file may have changed since
    // it was hashed above.
    let bytes = read(&mut source)?;
    let digest = Sha256::digest(&bytes).into();
    Ok((
        compile_bytes(engine, &bytes, &digest, directory.as_ref())?,
        digest,
    ))
}

fn cache_key(engine: &Engine, digest: &str) -> String {
    let mut compatibility = std::collections::hash_map::DefaultHasher::new();
    engine
        .precompile_compatibility_hash()
        .hash(&mut compatibility);
    format!("{digest}-{:x}", compatibility.finish())
}

fn compile_bytes(
    engine: &Engine,
    source: &[u8],
    digest: &[u8; 32],
    directory: Option<&File>,
) -> Result<Component> {
    let Some(directory) = directory else {
        return Ok(Component::new(engine, source)?);
    };
    let key = cache_key(engine, &digest_hex(digest));
    if let Some(component) = load(engine, directory, &key) {
        return Ok(component);
    }
    let component = Component::new(engine, source)?;
    if let Ok(bytes) = component.serialize()
        && let Ok(published) = save(directory, &key, &bytes)
        && let Some(mapped) = map(engine, &published)
    {
        return Ok(mapped);
    }
    Ok(component)
}

pub(super) fn prepare_mapped(
    engine: &Engine,
    digest: &str,
    directory: &File,
    rewrite: impl FnOnce() -> Result<Vec<u8>>,
) -> Result<Component> {
    let key = cache_key(engine, digest);
    if let Some(component) = load(engine, directory, &key) {
        return Ok(component);
    }
    let shard = Sha256::digest(key.as_bytes())[0] % BUILD_LOCK_SHARDS;
    let _preparation = lock(directory, &format!("checkpoint-build-{shard}.lock"))?;
    if let Some(component) = load(engine, directory, &key) {
        return Ok(component);
    }
    let published = save(directory, &key, &engine.precompile_component(&rewrite()?)?)?;
    map(engine, &published).ok_or_else(|| anyhow::anyhow!("could not map the prepared checkpoint"))
}

fn artifact_name(key: &str, digest: &str) -> String {
    format!("{key}.{digest}{COMPONENT_SUFFIX}")
}

fn owns_key(key: &str) -> bool {
    key.split_once('-').is_some_and(|(source, compatibility)| {
        sha256_hex(source)
            && !compatibility.is_empty()
            && compatibility.len() <= 16
            && lowercase_hex(compatibility)
    })
}

fn artifact_parts(name: &str) -> Option<(&str, &str)> {
    let (key, digest) = name.strip_suffix(COMPONENT_SUFFIX)?.split_once('.')?;
    (owns_key(key) && sha256_hex(digest)).then_some((key, digest))
}

fn owns_staging(name: &str) -> bool {
    let Some(target) = staged_target(name, STAGING_SUFFIX) else {
        return false;
    };
    artifact_parts(target).is_some() || target.strip_suffix(ENTRY_SUFFIX).is_some_and(owns_key)
}

fn artifact(directory: &File, key: &str, expected: &str, limit: u64) -> Result<File> {
    let mut file = private_file(directory, &artifact_name(key, expected))?;
    anyhow::ensure!(file.metadata()?.len() <= limit, "cache entry too large");
    anyhow::ensure!(digest(&mut file)? == expected, "corrupt cache entry");
    Ok(file)
}

// Publish the immutable artifact before replacing its pointer. The returned
// artifact is opened under the lock: another launcher's eviction can remove
// the entry as soon as the lock is released.
fn save(directory: &File, key: &str, code: &[u8]) -> Result<File> {
    anyhow::ensure!(code.len() as u64 <= CACHE_BYTES, "cache entry too large");
    let code_digest = format!("{:x}", Sha256::digest(code));
    let (target, entry_name) = (
        artifact_name(key, &code_digest),
        format!("{key}{ENTRY_SUFFIX}"),
    );
    let (staged_artifact, staged_entry) = (
        staging_name(&target, STAGING_SUFFIX)?,
        staging_name(&entry_name, STAGING_SUFFIX)?,
    );
    let result = (|| -> Result<File> {
        stage(directory, &staged_artifact, &[code])?;
        stage(directory, &staged_entry, &[code_digest.as_bytes()])?;
        let _lock = lock(directory, PUBLICATION_LOCK)?;
        let previous = pointer(directory, key).ok();
        // An intact artifact stays, so launchers that mapped it keep sharing
        // its pages with new ones.
        let published = match artifact(directory, key, &code_digest, CACHE_BYTES) {
            Ok(published) => published,
            Err(_) => {
                rename(directory, &staged_artifact, &target)?;
                artifact(directory, key, &code_digest, CACHE_BYTES)?
            }
        };
        if previous.as_deref() != Some(code_digest.as_str()) {
            rename(directory, &staged_entry, &entry_name)?;
        }
        if let Some(previous) = previous.filter(|previous| *previous != code_digest) {
            unlink(directory, &artifact_name(key, &previous));
        }
        evict(directory);
        Ok(published)
    })();
    unlink(directory, &staged_artifact);
    unlink(directory, &staged_entry);
    result
}

// The publication lock covers this scan and removal so a writer cannot
// replace an entry while the sweep is using its previous size and digest.
// Leave shard lock files in place while other launchers may hold them.
fn evict(directory: &File) {
    let mut pointed = std::collections::HashMap::new();
    let mut artifacts = std::collections::HashMap::new();
    for name in names(directory) {
        if let Some(key) = name.strip_suffix(ENTRY_SUFFIX).filter(|key| owns_key(key)) {
            if let Ok(digest) = pointer(directory, key) {
                pointed.insert(key.to_owned(), digest);
            }
            continue;
        }
        if owns_staging(&name) {
            remove_abandoned(directory, &name);
            continue;
        }
        if let Some((key, digest)) = artifact_parts(&name)
            && let Ok(stat) = entry_stat(directory, &name)
        {
            artifacts.insert((key.to_owned(), digest.to_owned()), stat);
        }
    }

    let mut removals = Vec::new();
    for ((key, digest), stat) in artifacts {
        if pointed.get(&key) == Some(&digest) {
            removals.push(Eviction {
                stat,
                entry: (key, digest),
            });
        } else {
            remove_abandoned(directory, &artifact_name(&key, &digest));
        }
    }
    trim(removals, |(key, digest)| {
        unlink(directory, &format!("{key}{ENTRY_SUFFIX}"));
        unlink(directory, &artifact_name(&key, &digest))
    });
}

pub(crate) fn digest_hex(digest: &[u8; 32]) -> String {
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn read(file: &mut File) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    Ok(bytes)
}

fn sha256(file: &mut File) -> Result<[u8; 32]> {
    let mut hasher = Sha256::new();
    std::io::copy(file, &mut hasher)?;
    Ok(hasher.finalize().into())
}

fn digest(file: &mut File) -> Result<String> {
    Ok(digest_hex(&sha256(file)?))
}

fn load(engine: &Engine, directory: &File, key: &str) -> Option<Component> {
    map(
        engine,
        &artifact(directory, key, &pointer(directory, key).ok()?, CACHE_BYTES).ok()?,
    )
}

fn map(engine: &Engine, file: &File) -> Option<Component> {
    // This private, non-symlink file contains host-generated code. The digest
    // detects accidental corruption; it does not authenticate same-user writes.
    // Mapping the verified descriptor lets processes share the code's pages;
    // removing the entry later doesn't change this file.
    unsafe { Component::deserialize_file(engine, format!("/dev/fd/{}", file.as_raw_fd())) }.ok()
}

fn pointer(directory: &File, key: &str) -> Result<String> {
    let mut digest = String::new();
    private_file(directory, &format!("{key}{ENTRY_SUFFIX}"))?
        .take(65)
        .read_to_string(&mut digest)?;
    anyhow::ensure!(sha256_hex(&digest), "invalid cache entry");
    Ok(digest)
}

#[cfg(test)]
mod tests {
    use super::super::store::trusted_directory;
    use super::*;
    use crate::unix::open_at;
    use std::fs;
    use std::io::Write;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    use std::path::PathBuf;

    fn fixture() -> (tempfile::TempDir, Engine, PathBuf, PathBuf) {
        let base = tempfile::tempdir().unwrap();
        let source = base.path().join("empty.wasm");
        fs::write(&source, b"\0asm\x0d\0\x01\0").unwrap();
        let root = base.path().join("root");
        fs::create_dir(&root).unwrap();
        (base, super::super::engine(false).unwrap(), source, root)
    }

    #[test]
    fn corrupt_and_incompatible_entries_are_recompiled() {
        let (base, engine, source, root) = fixture();
        let directory = base.path().join("cache");
        let cache = CacheLocation::Directory(directory.clone());
        cache.compile(&engine, &source, Some(&root)).unwrap();
        let [key] = &keys(&directory)[..] else {
            panic!("expected one entry");
        };
        let private = trusted_directory(&directory, Some(&root)).unwrap();
        let artifact = directory.join(artifact_name(key, &pointer(&private, key).unwrap()));
        fs::write(&artifact, b"corrupt").unwrap();
        assert!(load(&engine, &private, key).is_none());
        cache.compile(&engine, &source, Some(&root)).unwrap();
        assert!(load(&engine, &private, key).is_some());

        let other = Component::new(
            &super::super::engine(true).unwrap(),
            fs::read(&source).unwrap(),
        )
        .unwrap()
        .serialize()
        .unwrap();
        save(&private, key, &other).unwrap();
        assert!(load(&engine, &private, key).is_none());
        assert!(!artifact.exists(), "a replaced artifact is removed");
        cache.compile(&engine, &source, Some(&root)).unwrap();
        assert!(load(&engine, &private, key).is_some());
    }

    #[test]
    fn insecure_explicit_cache_directories_fall_back_without_writes() {
        let (base, engine, source, root) = fixture();
        let directory = base.path().join("cache");
        fs::create_dir(&directory).unwrap();
        fs::set_permissions(&directory, fs::Permissions::from_mode(0o777)).unwrap();
        let link = base.path().join("link");
        std::os::unix::fs::symlink(&root, &link).unwrap();
        for path in [directory.clone(), root.join("cache"), link.join("cache")] {
            CacheLocation::Directory(path)
                .compile(&engine, &source, Some(&root))
                .unwrap();
        }
        assert_eq!(fs::metadata(&directory).unwrap().mode() & 0o777, 0o777);
        assert_eq!(fs::read_dir(&directory).unwrap().count(), 0);
        assert!(!root.join("cache").exists());
    }

    #[test]
    fn eviction_removes_old_entries_to_bound_disk_use() {
        let (base, _engine, _source, root) = fixture();
        let path = base.path().join("cache");
        let directory = trusted_directory(&path, Some(&root)).unwrap();
        let [old, recent, gone] = ['a', 'c', 'd'].map(component_key);
        let legacy = format!("{}-1", "b".repeat(64));
        entry(&directory, &old, "a", CACHE_BYTES + 1)
            .set_modified(std::time::SystemTime::UNIX_EPOCH)
            .unwrap();
        let legacy_name = format!("{legacy}.{}.cwasm", "b".repeat(64));
        open_at(&directory, &legacy_name, libc::O_CREAT | libc::O_WRONLY)
            .unwrap()
            .set_len(CACHE_BYTES)
            .unwrap();
        open_at(
            &directory,
            &format!("{legacy}.entry"),
            libc::O_CREAT | libc::O_WRONLY,
        )
        .unwrap()
        .write_all("b".repeat(64).as_bytes())
        .unwrap();
        entry(&directory, &recent, "a", 3);
        let active = format!(".{recent}{ENTRY_SUFFIX}.123.1{STAGING_SUFFIX}");
        open_at(&directory, &active, libc::O_CREAT | libc::O_WRONLY)
            .unwrap()
            .set_len(CACHE_BYTES)
            .unwrap();
        let orphan = artifact_name(&gone, &"c".repeat(64));
        let abandoned = format!(".{orphan}.123.2{STAGING_SUFFIX}");
        for name in [&abandoned, &orphan] {
            open_at(&directory, name, libc::O_CREAT | libc::O_WRONLY)
                .unwrap()
                .set_modified(std::time::SystemTime::UNIX_EPOCH)
                .unwrap();
        }
        evict(&directory);
        for name in [
            format!("{old}{ENTRY_SUFFIX}"),
            artifact_name(&old, &"a".repeat(64)),
            abandoned,
            orphan,
        ] {
            assert!(!path.join(&name).exists(), "{name}");
        }
        assert!(path.join(format!("{legacy}.entry")).exists());
        assert!(path.join(legacy_name).exists());
        assert!(path.join(active).exists());
        assert!(path.join(format!("{recent}{ENTRY_SUFFIX}")).exists());
        assert!(path.join(artifact_name(&recent, &"a".repeat(64))).exists());
    }

    fn component_key(digit: char) -> String {
        format!("{}-1", digit.to_string().repeat(64))
    }

    #[test]
    fn a_published_artifact_maps_after_its_entry_is_evicted() {
        let (base, engine, source, root) = fixture();
        let directory = trusted_directory(&base.path().join("cache"), Some(&root)).unwrap();
        let key = cache_key(&engine, &"c".repeat(64));
        let code = engine
            .precompile_component(&fs::read(&source).unwrap())
            .unwrap();
        let published = save(&directory, &key, &code).unwrap();
        for name in names(&directory) {
            unlink(&directory, &name);
        }
        assert!(load(&engine, &directory, &key).is_none());
        assert!(map(&engine, &published).is_some());
    }

    #[test]
    fn publication_waits_for_eviction() {
        let (base, _engine, _source, root) = fixture();
        let directory = trusted_directory(&base.path().join("cache"), Some(&root)).unwrap();
        let key = component_key('b');
        entry(&directory, &key, "a", CACHE_BYTES + 1);

        std::thread::scope(|scope| {
            let sweep = lock(&directory, PUBLICATION_LOCK).unwrap();
            let writer = scope.spawn(|| save(&directory, &key, b"replacement"));
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            let staged = loop {
                if names(&directory)
                    .iter()
                    .any(|name| staged_target(name, STAGING_SUFFIX).is_some())
                {
                    break true;
                }
                if writer.is_finished() || std::time::Instant::now() >= deadline {
                    break false;
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            };
            let before_sweep = pointer(&directory, &key);
            evict(&directory);
            drop(sweep);
            writer.join().unwrap().unwrap();
            assert!(staged);
            assert_eq!(before_sweep.unwrap(), "a".repeat(64));
        });

        assert_eq!(
            pointer(&directory, &key).unwrap(),
            format!("{:x}", Sha256::digest(b"replacement"))
        );
    }

    /// Writes an entry for `key` pointing to an artifact of `bytes` zero
    /// bytes, named by `digest` repeated, without checking its contents.
    fn entry(directory: &File, key: &str, digest: &str, bytes: u64) -> File {
        let digest = digest.repeat(64);
        open_at(
            directory,
            &format!("{key}{ENTRY_SUFFIX}"),
            libc::O_CREAT | libc::O_WRONLY | libc::O_TRUNC,
        )
        .unwrap()
        .write_all(digest.as_bytes())
        .unwrap();
        let artifact = open_at(
            directory,
            &artifact_name(key, &digest),
            libc::O_CREAT | libc::O_WRONLY,
        )
        .unwrap();
        artifact.set_len(bytes).unwrap();
        artifact
    }

    #[test]
    fn concurrent_first_use_publishes_complete_files() {
        let (base, engine, source, root) = fixture();
        let directory = base.path().join("cache");
        std::thread::scope(|scope| {
            for _ in 0..8 {
                let cache = CacheLocation::Directory(directory.clone());
                let engine = &engine;
                let source = &source;
                let root = &root;
                scope.spawn(move || {
                    cache.compile(engine, source, Some(root)).unwrap();
                });
            }
        });
        let private = trusted_directory(&directory, Some(&root)).unwrap();
        let keys = keys(&directory);
        assert_eq!(keys.len(), 1);
        for key in keys {
            assert!(load(&engine, &private, &key).is_some());

            // Republishing keeps the artifact other launchers may have mapped.
            let name = artifact_name(&key, &pointer(&private, &key).unwrap());
            let inode = entry_inode(&directory, &name);
            let code = fs::read(directory.join(&name)).unwrap();
            save(&private, &key, &code).unwrap();
            assert_eq!(entry_inode(&directory, &name), inode);
        }
        let names: Vec<_> = fs::read_dir(&directory)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        assert_eq!(
            names
                .iter()
                .filter(|name| name.ends_with(COMPONENT_SUFFIX))
                .count(),
            1
        );
        assert!(
            !names.iter().any(|name| name.ends_with(STAGING_SUFFIX)),
            "{names:?}"
        );
    }

    fn keys(directory: &Path) -> Vec<String> {
        fs::read_dir(directory)
            .unwrap()
            .filter_map(|entry| {
                let name = entry.unwrap().file_name().into_string().unwrap();
                name.strip_suffix(ENTRY_SUFFIX).map(str::to_owned)
            })
            .collect()
    }

    fn entry_inode(directory: &Path, name: &str) -> u64 {
        fs::metadata(directory.join(name)).unwrap().ino()
    }
}
