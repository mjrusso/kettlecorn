use super::CacheLocation;
use anyhow::{Context, Result, ensure};
use std::collections::HashSet;
use std::fs;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};

#[derive(Default)]
pub struct RootOptions {
    pub app: Option<PathBuf>,
    pub certificates: Option<PathBuf>,
    pub directories: Vec<(PathBuf, PathBuf)>,
    pub files: Vec<(PathBuf, PathBuf)>,
    pub cache: CacheLocation,
}

pub(crate) fn populate(
    source: &Path,
    root: &Path,
    options: &RootOptions,
    certificate_path: Option<&str>,
    excluded: &[PathBuf],
) -> Result<()> {
    fs::DirBuilder::new()
        .mode(0o700)
        .create(root)
        .with_context(|| format!("create private root {}", root.display()))?;
    let result = (|| {
        copy_contents(source, root, &mut HashSet::new(), excluded)?;
        if let Some(app) = &options.app {
            copy_directory(app, &root.join("app"), &mut HashSet::new(), excluded)?;
        }
        for (source, destination) in &options.directories {
            let destination = root.join(guest_relative_path(destination)?);
            copy_directory(source, &destination, &mut HashSet::new(), excluded)?;
        }
        for (source, destination) in &options.files {
            copy_file(
                &resolve_source(source)?,
                &root.join(guest_relative_path(destination)?),
                excluded,
            )?;
        }
        if let Some(certificates) = &options.certificates {
            let path = certificate_path.context("runtime does not define KETTLECORN_CACERTFILE")?;
            copy_file(
                &resolve_source(certificates)?,
                &root.join(guest_relative_path(Path::new(path))?),
                excluded,
            )?;
        }
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_dir_all(root);
    }
    result
}

fn guest_relative_path(path: &Path) -> Result<PathBuf> {
    ensure!(
        path.is_absolute(),
        "guest destination must be absolute: {}",
        path.display()
    );
    let mut relative = PathBuf::new();
    for component in path.components() {
        match component {
            Component::RootDir => {}
            Component::Normal(name) => relative.push(name),
            _ => anyhow::bail!("invalid guest destination: {}", path.display()),
        }
    }
    ensure!(
        !relative.as_os_str().is_empty(),
        "guest destination cannot replace the root"
    );
    Ok(relative)
}

/// Validated absolute guest paths for writable scratch directories.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WritableDirs(Vec<(PathBuf, String)>);

impl WritableDirs {
    /// Rejects invalid, non-UTF-8, and overlapping guest paths.
    pub fn new(paths: impl IntoIterator<Item = PathBuf>) -> Result<Self, crate::Error> {
        Self::parse(paths).map_err(crate::Error::InvalidOptions)
    }

    fn parse(paths: impl IntoIterator<Item = PathBuf>) -> Result<Self> {
        let mut directories: Vec<(PathBuf, String)> = Vec::new();
        for path in paths {
            let relative = guest_relative_path(&path)?;
            let guest = Path::new("/")
                .join(&relative)
                .into_os_string()
                .into_string()
                .map_err(|_| anyhow::anyhow!("writable directory must be UTF-8"))?;
            ensure!(
                !directories
                    .iter()
                    .any(|(other, _)| relative.starts_with(other) || other.starts_with(&relative)),
                "overlapping writable directories at {guest}"
            );
            directories.push((relative, guest));
        }
        Ok(Self(directories))
    }

    fn check(&self, root: &Path) -> Result<()> {
        for (relative, guest) in &self.0 {
            check_scratch(root, relative).with_context(|| format!("writable directory {guest}"))?;
        }
        Ok(())
    }

    pub(super) fn stage(&self, root: &Path) -> Result<()> {
        self.check(root)?;
        for (host, guest) in self.mounts(root) {
            fs::create_dir_all(host)
                .with_context(|| format!("create writable directory {guest}"))?;
        }
        Ok(())
    }

    pub(super) fn mounts(&self, root: &Path) -> impl Iterator<Item = (PathBuf, &str)> {
        self.0
            .iter()
            .map(|(relative, guest)| (root.join(relative), guest.as_str()))
    }
}

fn check_scratch(root: &Path, path: &Path) -> Result<()> {
    let mut target = root.to_path_buf();
    for component in path.components() {
        target.push(component.as_os_str());
        match fs::symlink_metadata(&target) {
            Ok(metadata) => ensure!(metadata.is_dir(), "{} is not a directory", target.display()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error.into()),
        }
    }
    let entry = fs::read_dir(&target)
        .and_then(|mut entries| entries.next().transpose())
        .with_context(|| format!("read {}", target.display()))?;
    ensure!(entry.is_none(), "directory must be empty after staging");
    Ok(())
}

fn copy_directory(
    source: &Path,
    destination: &Path,
    ancestors: &mut HashSet<PathBuf>,
    excluded: &[PathBuf],
) -> Result<()> {
    let metadata = fs::metadata(source).with_context(|| format!("read {}", source.display()))?;
    ensure!(metadata.is_dir(), "not a directory: {}", source.display());
    fs::create_dir_all(destination)?;
    fs::set_permissions(
        destination,
        fs::Permissions::from_mode(metadata.permissions().mode() & 0o777 | 0o700),
    )?;
    copy_contents(source, destination, ancestors, excluded)
}

fn copy_contents(
    source: &Path,
    destination: &Path,
    ancestors: &mut HashSet<PathBuf>,
    excluded: &[PathBuf],
) -> Result<()> {
    let canonical = resolve_source(source)?;
    check_excluded(&canonical, excluded)?;
    ensure!(
        !destination.canonicalize()?.starts_with(&canonical),
        "cannot copy a directory into itself: {}",
        source.display()
    );
    ensure!(
        ancestors.insert(canonical.clone()),
        "directory symlink cycle: {}",
        source.display()
    );
    let result = (|| {
        for entry in fs::read_dir(&canonical)? {
            let entry = entry?;
            let target = destination.join(entry.file_name());
            let path = if entry.file_type()?.is_symlink() {
                resolve_source(&entry.path())?
            } else {
                entry.path()
            };
            if is_excluded(&path, excluded) {
                continue;
            }
            if fs::metadata(&path)?.is_dir() {
                copy_directory(&path, &target, ancestors, excluded)?;
            } else {
                copy_file(&path, &target, excluded)?;
            }
        }
        Ok(())
    })();
    ancestors.remove(&canonical);
    result
}

fn resolve_source(source: &Path) -> Result<PathBuf> {
    source
        .canonicalize()
        .with_context(|| format!("read {}", source.display()))
}

fn is_excluded(source: &Path, excluded: &[PathBuf]) -> bool {
    excluded.iter().any(|path| source.starts_with(path))
}

fn check_excluded(source: &Path, excluded: &[PathBuf]) -> Result<()> {
    ensure!(
        !is_excluded(source, excluded),
        "the checkpoint cache cannot be copied into a guest root"
    );
    Ok(())
}

fn copy_file(source: &Path, destination: &Path, excluded: &[PathBuf]) -> Result<()> {
    check_excluded(source, excluded)?;
    let metadata = fs::metadata(source).with_context(|| format!("read {}", source.display()))?;
    ensure!(
        metadata.is_file(),
        "not a regular file: {}",
        source.display()
    );
    if let Ok(target) = fs::metadata(destination) {
        ensure!(
            metadata.dev() != target.dev() || metadata.ino() != target.ino(),
            "cannot copy a file onto itself: {}",
            source.display()
        );
    }
    if let Some(parent) = destination.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::copy(source, destination)
        .with_context(|| format!("copy {} to {}", source.display(), destination.display()))?;
    fs::set_permissions(
        destination,
        fs::Permissions::from_mode(metadata.permissions().mode() & 0o777 | 0o200),
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn writable_paths_are_validated_before_staging() {
        for (paths, expected) in [
            (vec!["/"], "cannot replace the root"),
            (vec!["relative"], "must be absolute"),
            (vec!["/tmp/../home"], "invalid guest destination"),
            (
                vec!["/tmp", "/tmp/child"],
                "overlapping writable directories",
            ),
            (vec!["/tmp", "/tmp/."], "overlapping writable directories"),
        ] {
            let result = WritableDirs::new(paths.into_iter().map(PathBuf::from));
            let Err(crate::Error::InvalidOptions(error)) = result else {
                panic!("expected invalid options for {expected}");
            };
            assert!(error.to_string().contains(expected), "{error:#}");
        }
    }

    #[test]
    fn writable_mounts_require_empty_real_directories() {
        let root = tempfile::tempdir().unwrap();
        fs::create_dir(root.path().join("tmp")).unwrap();
        fs::write(root.path().join("tmp/file"), "").unwrap();
        symlink(root.path().join("tmp"), root.path().join("link")).unwrap();
        for (path, expected) in [
            ("/tmp", "directory must be empty after staging"),
            ("/link/nested", "is not a directory"),
            ("/tmp/file", "is not a directory"),
        ] {
            let directories = WritableDirs::new([path.into()]).unwrap();
            let error = directories.stage(root.path()).unwrap_err();
            assert!(format!("{error:#}").contains(expected));
        }

        let directories = WritableDirs::new(["/scratch/nested".into()]).unwrap();
        directories.stage(root.path()).unwrap();
        assert!(root.path().join("scratch/nested").is_dir());
    }

    #[test]
    fn assembles_writable_copies_with_app_code_files_and_selected_certificates() {
        let base = tempfile::tempdir().unwrap();
        let source = base.path().join("runtime");
        fs::create_dir(&source).unwrap();
        let shared = base.path().join("shared");
        fs::create_dir(&shared).unwrap();
        fs::write(shared.join("module.beam"), "runtime").unwrap();
        fs::set_permissions(
            shared.join("module.beam"),
            fs::Permissions::from_mode(0o444),
        )
        .unwrap();
        symlink(&shared, source.join("lib")).unwrap();
        fs::create_dir(source.join("app")).unwrap();
        fs::write(source.join("app/app"), "old entrypoint").unwrap();
        let app = base.path().join("app");
        fs::create_dir(&app).unwrap();
        fs::write(app.join("app"), "entrypoint").unwrap();
        let script = base.path().join("script.exs");
        fs::write(&script, "IO.puts(:ok)").unwrap();
        let certs = base.path().join("selected.pem");
        fs::write(&certs, "selected certificates").unwrap();
        fs::set_permissions(&source, fs::Permissions::from_mode(0o555)).unwrap();
        let root = base.path().join("root");
        populate(
            &source,
            &root,
            &RootOptions {
                app: Some(app),
                certificates: Some(certs),
                directories: vec![(shared.clone(), PathBuf::from("/code/0"))],
                files: vec![(script, PathBuf::from("/work/script.exs"))],
                ..RootOptions::default()
            },
            Some("/custom/trust/roots.pem"),
            &[],
        )
        .unwrap();
        assert_eq!(fs::read(root.join("app/app")).unwrap(), b"entrypoint");
        assert_eq!(
            fs::read(root.join("code/0/module.beam")).unwrap(),
            b"runtime"
        );
        assert_eq!(
            fs::read(root.join("work/script.exs")).unwrap(),
            b"IO.puts(:ok)"
        );
        assert_eq!(
            fs::read(root.join("custom/trust/roots.pem")).unwrap(),
            b"selected certificates"
        );
        assert!(
            !fs::symlink_metadata(root.join("lib"))
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(
            fs::metadata(&root).unwrap().permissions().mode() & 0o777,
            0o700
        );
        fs::write(root.join("lib/module.beam"), "private").unwrap();
        assert_eq!(fs::read(shared.join("module.beam")).unwrap(), b"runtime");
        assert_eq!(
            fs::metadata(shared.join("module.beam"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o444
        );
        assert_eq!(
            fs::metadata(&source).unwrap().permissions().mode() & 0o777,
            0o555
        );
        fs::set_permissions(&source, fs::Permissions::from_mode(0o700)).unwrap();
    }

    #[test]
    fn failures_remove_partial_roots_and_preserve_existing_destinations() {
        let base = tempfile::tempdir().unwrap();
        let source = base.path().join("runtime");
        fs::create_dir(&source).unwrap();
        fs::write(source.join("copied"), "runtime").unwrap();
        let root = base.path().join("root");
        let options = RootOptions {
            app: Some(base.path().join("missing")),
            ..RootOptions::default()
        };
        assert!(populate(&source, &root, &options, None, &[]).is_err());
        assert!(!root.exists());
        fs::create_dir(&root).unwrap();
        fs::write(root.join("keep"), "original").unwrap();
        assert!(populate(&source, &root, &RootOptions::default(), None, &[]).is_err());
        assert_eq!(fs::read(root.join("keep")).unwrap(), b"original");
    }

    #[test]
    fn rejects_escaping_destinations_and_directory_cycles() {
        let base = tempfile::tempdir().unwrap();
        let source = base.path().join("runtime");
        fs::create_dir(&source).unwrap();
        let input = base.path().join("cert.pem");
        fs::write(&input, "certificates").unwrap();
        let options = RootOptions {
            certificates: Some(input),
            ..RootOptions::default()
        };
        let root = base.path().join("root");
        assert!(populate(&source, &root, &options, Some("/../escaped"), &[]).is_err());
        assert!(!root.exists());
        assert!(!base.path().join("escaped").exists());
        symlink(&source, source.join("cycle")).unwrap();
        assert!(populate(&source, &root, &RootOptions::default(), None, &[]).is_err());
        assert!(!root.exists());
        fs::remove_file(source.join("cycle")).unwrap();
        assert!(
            populate(
                &source,
                &source.join("child"),
                &RootOptions::default(),
                None,
                &[],
            )
            .is_err()
        );
        assert!(!source.join("child").exists());
    }
}
