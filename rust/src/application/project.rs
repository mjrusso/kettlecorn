use super::artifact::{Built, CacheSlot};
use super::bundle::{self, BundleImage, Files};
use super::job::{Access, Job, Kind};
use super::packages::PackageSet;
use super::{ApplicationCache, Compilation, GuestLimits, Report, blocking};
use crate::{Error, Runtime};
use anyhow::{Result, ensure};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// A Mix project: `mix.exs`, `mix.lock`, and the files they use, by relative path.
#[derive(Clone, Debug)]
pub struct ProjectRequest {
    pub files: BTreeMap<String, Vec<u8>>,
}

impl ProjectRequest {
    /// Reads `mix.exs`, `mix.lock` if present, and the files under `config/`,
    /// `include/`, `lib/`, `priv/`, and `src/` of a project directory.
    pub fn from_directory(directory: impl AsRef<Path>) -> Result<Self, Error> {
        let directory = directory.as_ref();
        let read = || {
            let mut files = Files::new();
            let mut budget = bundle::BundleBudget::new();
            for name in ["mix.exs", "mix.lock"] {
                let path = directory.join(name);
                match path.symlink_metadata() {
                    Ok(_) => {
                        files.insert(name.into(), budget.read_file(&path, bundle::MAX_BYTES)?);
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error.into()),
                }
            }
            for name in ["config", "include", "lib", "priv", "src"] {
                let path = directory.join(name);
                match bundle::require_directory(&path) {
                    Ok(()) => bundle::read_tree_into(&path, name, &mut budget, &mut files)?,
                    Err(error)
                        if error
                            .downcast_ref::<std::io::Error>()
                            .is_some_and(|error| error.kind() == std::io::ErrorKind::NotFound) => {}
                    Err(error) => return Err(error),
                }
            }
            Ok(Self { files })
        };
        read().map_err(Error::InvalidRequest)
    }
}

/// Limits, caches, and download policy for [`Runtime::compile_project`].
#[derive(Clone, Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ProjectOptions {
    /// Limits for each guest. The default allows 1 GiB and five minutes, since
    /// a project compiles its dependencies too.
    #[serde(deserialize_with = "GuestLimits::deserialize_project")]
    pub limits: GuestLimits,
    /// Also report the calls of every application in the bundle, as
    /// [`super::CompileOptions::calls`] does.
    pub calls: bool,
    /// Where compiled projects and their package builds are cached.
    pub cache: ApplicationCache,
    /// Reuse dependency builds when only `lib/` or `src/` changes. Enable this
    /// only if `mix.exs` and configuration can run without those directories and
    /// configure dependencies the same way. [`ApplicationCache::Disabled`]
    /// also disables reuse.
    pub reuse_package_builds: bool,
    /// A directory of `<name>-<version>.tar` files, such as Hex's
    /// `~/.hex/packages/hexpm`, searched before the package cache.
    pub package_directory: Option<PathBuf>,
    /// Where downloaded package tarballs are kept, by checksum.
    pub packages: ApplicationCache,
    /// Allow downloads from repo.hex.pm. When disabled, builds read tarballs
    /// from `package_directory` or `packages`. A compiled-bundle cache hit skips
    /// package lookup.
    pub download: bool,
}

impl Default for ProjectOptions {
    fn default() -> Self {
        Self {
            limits: GuestLimits::project(),
            calls: false,
            cache: ApplicationCache::PerUser,
            reuse_package_builds: false,
            package_directory: None,
            packages: ApplicationCache::PerUser,
            download: true,
        }
    }
}

impl Runtime {
    /// Builds a Mix project for production in a guest using the runtime's Mix.
    /// Projects with Hex dependencies need a `mix.lock`. The launcher looks for each package in the package
    /// directory, then in the package cache. If downloads are enabled, a separate
    /// guest fetches missing packages from repo.hex.pm. That guest has HTTP access
    /// only to repo.hex.pm and runs no package code. Every package must match its
    /// checksum in the lock. With [`ProjectOptions::reuse_package_builds`], package
    /// builds are also cached apart from the project's code.
    /// Call on a Tokio runtime with I/O and time enabled.
    pub async fn compile_project(
        &self,
        request: ProjectRequest,
        options: ProjectOptions,
    ) -> Result<Compilation, Error> {
        let cache_policy = options.cache.clone();
        let reuse = options.reuse_package_builds;
        let calls = options.calls;
        self.compile_cached(
            calls,
            &options.limits,
            bundle::Policy::Bundle,
            move |_, digest| {
                let files = request.files;
                check_files(&files).map_err(Error::InvalidRequest)?;
                let store = cache_policy.applications()?;
                let cache = store.as_ref().map(|store| {
                    CacheSlot::new(
                        store.clone(),
                        digest,
                        b"kettlecorn-project-5",
                        &[u8::from(calls), u8::from(reuse)],
                        |hash| bundle::hash_files(hash, &files),
                    )
                });
                let builds = store.filter(|_| reuse).map(|store| {
                    CacheSlot::new(store, digest, b"kettlecorn-package-builds-3", &[], |hash| {
                        bundle::hash_files(
                            hash,
                            files.iter().filter(|(path, _)| package_build_input(path)),
                        );
                    })
                });
                Ok(((files, builds), cache))
            },
            async |(files, entry)| {
                let packages = self
                    .packages(
                        &files,
                        &options.limits,
                        options.package_directory.clone(),
                        options.packages.clone(),
                        options.download,
                    )
                    .await?;
                let restore = self
                    .package_builds(entry, &packages, &files, &options)
                    .await?;
                let mode = Mode::Project { packages, restore };
                let compiled = self
                    .project_job(mode, files, &options.limits, Report::compiled)
                    .await?;
                let image = BundleImage::from_files(compiled.output).map_err(Error::Application)?;
                Ok(Built {
                    image,
                    diagnostics: compiled.diagnostics,
                })
            },
        )
        .await
    }

    async fn package_builds(
        &self,
        entry: Option<CacheSlot>,
        packages: &PackageSet,
        files: &Files,
        options: &ProjectOptions,
    ) -> Result<Option<Files>, Error> {
        let Some(entry) = entry.filter(|_| !packages.is_empty()) else {
            return Ok(None);
        };
        let cached = {
            let entry = entry.clone();
            blocking(move || entry.read::<()>().map(|(files, ())| files)).await?
        };
        if cached.is_some() {
            return Ok(cached);
        }
        let builds = self.build_packages(packages, files, options).await?;
        blocking(move || {
            if let Some(files) = &builds {
                entry.write(files, &());
            }
            builds
        })
        .await
    }

    /// Compiles the locked packages in a guest that sees only the project files their
    /// cache key covers, and returns each package's Mix build directory as
    /// `<app>/...`. The project builds its packages if this guest fails.
    async fn build_packages(
        &self,
        packages: &PackageSet,
        files: &Files,
        options: &ProjectOptions,
    ) -> Result<Option<Files>, Error> {
        let inputs = files
            .iter()
            .filter(|(path, _)| package_build_input(path))
            .map(|(path, bytes)| (path.clone(), bytes.clone()))
            .collect();
        let mode = Mode::Packages {
            packages: packages.clone(),
        };
        match self
            .project_job(mode, inputs, &options.limits, Report::compiled)
            .await
        {
            Ok(compiled) => Ok(Some(compiled.output)),
            Err(Error::ApplicationOutputLimit(_)) => Ok(None),
            Err(Error::Compile { .. } | Error::Execution(_)) => Ok(None),
            Err(error) => Err(error),
        }
    }

    pub(super) async fn project_job<T, R>(
        &self,
        mode: Mode,
        files: Files,
        limits: &GuestLimits,
        read: impl FnOnce(&Path, T) -> Result<R, Error> + Send + 'static,
    ) -> Result<R, Error>
    where
        T: serde::de::DeserializeOwned,
        R: Send + 'static,
    {
        Job::execute(
            self,
            Kind::PROJECT,
            limits,
            Access {
                tools: &["mix"],
                ..Access::default()
            },
            move |workspace| {
                bundle::write_files(&workspace.join("src"), &files)?;
                let (name, packages) = match &mode {
                    Mode::Requirements => ("requirements", &[][..]),
                    Mode::Packages { packages } => ("packages", packages.copy_to(workspace)?),
                    Mode::Project { packages, restore } => {
                        std::fs::create_dir(workspace.join("restore"))?;
                        if let Some(files) = restore {
                            bundle::write_files(&workspace.join("restore"), files)?;
                        }
                        ("project", packages.copy_to(workspace)?)
                    }
                };
                let request =
                    serde_json::to_vec(&serde_json::json!({"packages": packages, "mode": name}))?;
                Ok(request)
            },
            read,
        )
        .await
    }
}

/// What `Kettlecorn.ProjectCompiler` does with the project.
pub(super) enum Mode {
    /// Write the Hex dependencies of the prod build, for the resolver.
    Requirements,
    /// Compile only the packages.
    Packages { packages: PackageSet },
    /// Compile the project and its packages, starting from earlier package builds.
    Project {
        packages: PackageSet,
        restore: Option<Files>,
    },
}

pub(super) fn check_files(files: &Files) -> Result<()> {
    bundle::bounded(files)?;
    for path in files.keys() {
        ensure!(bundle::relative_path(path), "invalid project path {path:?}");
    }
    ensure!(files.contains_key("mix.exs"), "the project has no mix.exs");
    Ok(())
}

/// The project files that package builds see and are cached by. Code in `lib/` and
/// `src/` belongs to the project, which its packages cannot use.
fn package_build_input(path: &str) -> bool {
    !path.starts_with("lib/") && !path.starts_with("src/")
}
