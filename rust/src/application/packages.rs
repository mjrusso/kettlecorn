use super::bundle::{self, Files};
use super::job::{Access, Job, Kind};
use super::{ApplicationCache, CompileDiagnostic, GuestLimits, blocking};
use crate::engine::{ArtifactStore, NetworkAccess, NetworkRules};
use crate::{Error, Runtime};
use anyhow::{Context, Result, ensure};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tempfile::TempDir;

const MAX_TOTAL_TARBALL_BYTES: u64 = 64 * 1024 * 1024;

#[derive(Clone, Default)]
pub(super) struct PackageSet(Option<Arc<StagedPackages>>);

impl PackageSet {
    pub(super) fn is_empty(&self) -> bool {
        self.0.is_none()
    }

    pub(super) fn copy_to(&self, workspace: &Path) -> Result<&[Package]> {
        let Some(staged) = &self.0 else {
            return Ok(&[]);
        };
        let destination = workspace.join("packages");
        fs::create_dir(&destination)?;
        let mut copied = HashSet::new();
        for package in staged
            .packages
            .iter()
            .filter(|package| copied.insert(&package.checksum))
        {
            let name = package.filename();
            fs::copy(staged.directory.path().join(&name), destination.join(&name))?;
        }
        Ok(&staged.packages)
    }
}

struct StagedPackages {
    directory: TempDir,
    packages: Vec<Package>,
}

struct Staging {
    directory: TempDir,
    remaining: u64,
}

impl Staging {
    fn new() -> Result<Self> {
        Ok(Self {
            directory: bundle::private_tempdir().context("create package staging directory")?,
            remaining: MAX_TOTAL_TARBALL_BYTES,
        })
    }

    fn add(&mut self, filename: &str, bytes: &[u8]) -> Result<(), Error> {
        self.remaining = self
            .remaining
            .checked_sub(bytes.len() as u64)
            .ok_or_else(|| lock_failure("packages exceed the total tarball size limit"))?;
        fs::write(self.directory.path().join(filename), bytes)
            .context("stage package tarball")
            .map_err(Error::Application)?;
        Ok(())
    }

    fn adopt(&mut self, package: &Package, path: &Path, bytes: u64) -> Result<(), Error> {
        self.remaining -= bytes;
        let destination = self.directory.path().join(package.filename());
        fs::rename(path, destination)
            .context("stage downloaded tarball")
            .map_err(Error::Application)?;
        Ok(())
    }

    fn finish(self, packages: Vec<Package>) -> PackageSet {
        PackageSet(Some(Arc::new(StagedPackages {
            directory: self.directory,
            packages,
        })))
    }
}

#[derive(Serialize)]
#[serde(tag = "action", rename_all = "snake_case")]
enum PackagesAction {
    Plan {
        #[serde(skip)]
        lock: Vec<u8>,
    },
    Download {
        packages: Vec<Package>,
        max_bytes: u64,
    },
    Resolve {
        requirements: Vec<Requirement>,
        #[serde(skip)]
        lock: Option<Vec<u8>>,
        max_bytes: u64,
    },
}

impl PackagesAction {
    fn access(&self) -> Access {
        match self {
            Self::Plan { .. } => Access::default(),
            Self::Download { .. } => Access {
                http: NetworkAccess::Only(hex_rules()),
                ..Access::default()
            },
            Self::Resolve { .. } => Access {
                http: NetworkAccess::Only(hex_rules()),
                tools: &["hex_core", "hex_solver"],
            },
        }
    }

    fn stage(self, workspace: &Path) -> Result<Vec<u8>> {
        let lock = match &self {
            Self::Plan { lock } => Some(lock),
            Self::Resolve { lock, .. } => lock.as_ref(),
            Self::Download { .. } => None,
        };
        if let Some(lock) = lock {
            fs::write(workspace.join("mix.lock"), lock)?;
        }
        Ok(serde_json::to_vec(&self)?)
    }
}

impl Runtime {
    pub(super) async fn resolve_packages(
        &self,
        limits: &GuestLimits,
        cache: ApplicationCache,
        requirements: Vec<Requirement>,
        lock: Option<Vec<u8>>,
    ) -> Result<Vec<u8>, Error> {
        let action = PackagesAction::Resolve {
            requirements,
            lock,
            max_bytes: MAX_TOTAL_TARBALL_BYTES,
        };
        self.packages_job(limits, action, move |workspace, report: Resolved| {
            if let Some(store) = cache.packages()? {
                cache_resolved(&workspace.join("output"), &store).map_err(Error::Application)?;
            }
            Ok(report.lock.into_bytes())
        })
        .await
    }

    pub(super) async fn packages(
        &self,
        files: &Files,
        limits: &GuestLimits,
        local: Option<PathBuf>,
        cache: ApplicationCache,
        download: bool,
    ) -> Result<PackageSet, Error> {
        let Some(lock) = files.get("mix.lock").cloned() else {
            return Ok(PackageSet::default());
        };
        let listed = self
            .packages_job(
                limits,
                PackagesAction::Plan { lock },
                |_, report: Planned| validate_plan(report.packages),
            )
            .await?;
        if listed.is_empty() {
            return Ok(PackageSet::default());
        }

        let (staged, missing, listed, store) = blocking(move || {
            let store = cache.packages()?;
            let (staged, missing) = stage_available(&listed, local.as_deref(), store.as_ref())?;
            Ok::<_, Error>((staged, missing, listed, store))
        })
        .await??;
        if missing.is_empty() {
            return Ok(staged.finish(listed));
        }
        if !download {
            let names: Vec<_> = missing.iter().map(Package::to_string).collect();
            return Err(lock_failure(format!(
                "not in the package directory or cache, and downloads are off: {}",
                names.join(", ")
            )));
        }

        let action = PackagesAction::Download {
            packages: missing.clone(),
            max_bytes: staged.remaining,
        };
        self.packages_job(limits, action, move |workspace, _report: Downloaded| {
            let staged =
                stage_downloads(staged, missing, &workspace.join("output"), store.as_ref())?;
            Ok(staged.finish(listed))
        })
        .await
    }

    async fn packages_job<T: DeserializeOwned, R: Send + 'static>(
        &self,
        limits: &GuestLimits,
        action: PackagesAction,
        read: impl FnOnce(&Path, T) -> Result<R, Error> + Send + 'static,
    ) -> Result<R, Error> {
        Job::execute(
            self,
            Kind::PACKAGES,
            limits,
            action.access(),
            move |workspace| action.stage(workspace),
            read,
        )
        .await
    }
}

#[derive(Deserialize)]
struct Planned {
    packages: Vec<Package>,
}

#[derive(Deserialize)]
struct Downloaded {}

#[derive(Deserialize)]
struct Resolved {
    lock: String,
}

fn validate_plan(packages: Vec<Package>) -> Result<Vec<Package>, Error> {
    for package in &packages {
        package
            .validate()
            .map_err(|error| lock_failure(error.to_string()))?;
    }
    Ok(packages)
}

fn stage_available(
    listed: &[Package],
    local: Option<&Path>,
    store: Option<&ArtifactStore>,
) -> Result<(Staging, Vec<Package>), Error> {
    let mut staged = Staging::new().map_err(Error::Application)?;
    let mut missing = Vec::new();
    let mut by_checksum = BTreeMap::<_, Vec<_>>::new();
    for package in listed {
        by_checksum
            .entry(&package.checksum)
            .or_default()
            .push(package);
    }
    for candidates in by_checksum.into_values() {
        let package = candidates[0];
        let local = || {
            let directory = local?;
            candidates.iter().find_map(|candidate| {
                let path = directory.join(format!("{}-{}.tar", candidate.name, candidate.version));
                // A configured package directory can be a Nix link farm.
                let path = fs::canonicalize(path).ok()?;
                bundle::read_regular(&path, staged.remaining)
                    .ok()
                    .filter(|bytes| package.matches(bytes))
            })
        };
        let cached = || {
            store?
                .read(&package.checksum, staged.remaining)
                .ok()
                .filter(|bytes| package.matches(bytes))
        };
        match local().or_else(cached) {
            Some(bytes) => staged.add(&package.filename(), &bytes)?,
            None => missing.push(package.clone()),
        }
    }
    Ok((staged, missing))
}

fn stage_downloads(
    mut staged: Staging,
    missing: Vec<Package>,
    output: &Path,
    store: Option<&ArtifactStore>,
) -> Result<Staging, Error> {
    bundle::require_directory(output).map_err(Error::Application)?;
    for package in missing {
        let path = output.join(package.filename());
        let bytes = bundle::read_regular(&path, staged.remaining)
            .with_context(|| format!("read downloaded {package}"))
            .map_err(Error::Application)?;
        if !package.matches(&bytes) {
            return Err(lock_failure(format!(
                "{package} does not match its checksum"
            )));
        }
        if let Some(store) = store {
            let _ = store.write(&package.checksum, &bytes);
        }
        staged.adopt(&package, &path, bytes.len() as u64)?;
    }
    Ok(staged)
}

fn cache_resolved(output: &Path, store: &ArtifactStore) -> Result<()> {
    match output.symlink_metadata() {
        Ok(_) => bundle::require_directory(output)?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    }
    let mut remaining = MAX_TOTAL_TARBALL_BYTES;
    for entry in fs::read_dir(output)? {
        let entry = entry?;
        let bytes = bundle::read_regular(&entry.path(), remaining)?;
        remaining -= bytes.len() as u64;
        let checksum = format!("{:x}", Sha256::digest(&bytes));
        if entry.file_name() == format!("{checksum}.tar").as_str() {
            let _ = store.write(&checksum, &bytes);
        }
    }
    Ok(())
}

fn hex_rules() -> NetworkRules {
    NetworkRules::new(["repo.hex.pm:443".parse().expect("valid rule")]).expect("one rule")
}

// The project guest evaluates mix.exs. Validate its output before passing it to
// the resolver, which has an HTTP grant.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Requirement {
    app: String,
    package: String,
    requirement: String,
    #[serde(rename = "override")]
    overrides: bool,
}

impl Requirement {
    pub(super) fn validate(&self) -> Result<()> {
        bundle::application_name(&self.app)?;
        bundle::application_name(&self.package)?;
        ensure!(
            self.requirement.len() <= 255
                && self
                    .requirement
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b" .+-~<>=!".contains(&c)),
            "invalid requirement for {}",
            self.app
        );
        Ok(())
    }
}

// The lock key is the application name, which can differ from the Hex package name.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct Package {
    app: String,
    name: String,
    version: String,
    checksum: String,
}

impl Package {
    fn filename(&self) -> String {
        format!("{}.tar", self.checksum)
    }

    fn validate(&self) -> Result<()> {
        bundle::application_name(&self.app)?;
        bundle::application_name(&self.name)?;
        ensure!(
            !self.version.is_empty()
                && self.version.len() <= 255
                && self
                    .version
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b".+-".contains(&c)),
            "invalid version for {}",
            self.name
        );
        ensure!(
            self.checksum.len() == 64
                && self
                    .checksum
                    .bytes()
                    .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c)),
            "invalid checksum for {}",
            self.name
        );
        Ok(())
    }

    fn matches(&self, tarball: &[u8]) -> bool {
        format!("{:x}", Sha256::digest(tarball)) == self.checksum
    }
}

impl std::fmt::Display for Package {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{} {}", self.name, self.version)
    }
}

fn lock_failure(message: impl Into<String>) -> Error {
    Error::compile(vec![CompileDiagnostic::error(
        Some("mix.lock".into()),
        message.into(),
    )])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn staging_enforces_a_shared_tarball_budget() {
        let mut staged = Staging::new().unwrap();
        staged.remaining = 5;
        assert!(staged.add("first.tar", b"abc").is_ok());
        assert!(matches!(
            staged.add("second.tar", b"def"),
            Err(Error::Compile { .. })
        ));
        assert!(!staged.directory.path().join("second.tar").exists());
    }

    #[test]
    fn stages_one_local_tarball_for_multiple_lock_entries_even_with_a_bad_cache_entry() {
        let local = bundle::private_tempdir().unwrap();
        let cache = bundle::private_tempdir().unwrap();
        let bytes = b"valid tarball bytes";
        let checksum = format!("{:x}", Sha256::digest(bytes));
        let package = Package {
            app: "active".into(),
            name: "tarball".into(),
            version: "1.0.0".into(),
            checksum: checksum.clone(),
        };
        let alias = Package {
            app: "stale".into(),
            ..package.clone()
        };
        let filename = package.filename();
        fs::write(local.path().join("tarball-1.0.0.tar"), bytes).unwrap();
        let store =
            ArtifactStore::open(cache.path(), crate::engine::ArtifactKind::PACKAGE).unwrap();
        store.write(&checksum, bytes).unwrap();
        fs::write(
            cache.path().join(format!("package-{checksum}.tar")),
            b"bad cached bytes",
        )
        .unwrap();
        assert!(store.read(&checksum, 64).is_err());

        let listed = vec![package, alias];
        let (staged, missing) = stage_available(&listed, Some(local.path()), Some(&store)).unwrap();
        assert!(missing.is_empty());
        assert_eq!(
            staged.remaining,
            MAX_TOTAL_TARBALL_BYTES - bytes.len() as u64
        );
        let workspace = bundle::private_tempdir().unwrap();
        let set = staged.finish(listed);
        let entries = set.copy_to(workspace.path()).unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(
            fs::read(workspace.path().join("packages").join(filename)).unwrap(),
            bytes
        );
    }
}
