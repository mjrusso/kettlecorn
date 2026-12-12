use super::artifact::{Built, CacheSlot, CompileCache};
use super::bundle::{self, BundleImage, Files};
use super::job::{Job, Kind, Operation};
use super::packages::PackageSet;
use super::{ApplicationCache, Compilation, Compiled, GuestLimits, Report, blocking};
use crate::{Error, Runtime};
use anyhow::{Result, ensure};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// A Mix project: `mix.exs`, `mix.lock`, and the files they use, by relative path.
#[derive(Clone, Debug)]
pub struct ProjectRequest {
    /// File contents keyed by UTF-8 relative path.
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
                if bundle::metadata_if_present(&path)?.is_some() {
                    files.insert(name.into(), budget.read_file(&path, bundle::MAX_BYTES)?);
                }
            }
            for name in ["config", "include", "lib", "priv", "src"] {
                let path = directory.join(name);
                if let Some(metadata) = bundle::metadata_if_present(&path)? {
                    ensure!(
                        metadata.is_dir(),
                        "expected a directory at {}",
                        path.display()
                    );
                    bundle::read_tree_into(&path, name, &mut budget, &mut files)?;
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
        let reuse = options.reuse_package_builds;
        self.compile_cached(
            CompileCache {
                location: options.cache.clone(),
                version: b"kettlecorn-project-6",
                policy: bundle::Policy::Bundle,
                calls: options.calls,
            },
            &options.limits,
            move |_| {
                check_files(&request.files).map_err(Error::InvalidRequest)?;
                Ok(request.files)
            },
            move |files, hash| {
                bundle::hash_bytes(hash, &[u8::from(reuse)]);
                bundle::hash_files(hash, files);
            },
            async |files| {
                let packages = self
                    .packages(
                        &files,
                        &options.limits,
                        options.package_directory.clone(),
                        options.packages.clone(),
                        options.download,
                    )
                    .await?;
                let (files, restore) = self.package_builds(&packages, files, &options).await?;
                let job = ProjectJob {
                    mode: Mode::Project { packages, restore },
                    files,
                };
                let compiled = Job::execute(self, &options.limits, job).await?;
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
        packages: &PackageSet,
        files: Files,
        options: &ProjectOptions,
    ) -> Result<(Files, Option<Files>), Error> {
        if packages.is_empty() || !options.reuse_package_builds {
            return Ok((files, None));
        }
        let location = options.cache.clone();
        let digest = self.application.digest;
        let (files, entry, cached) = blocking(move || {
            let entry = location.applications()?.map(|store| {
                CacheSlot::new(
                    store,
                    &digest,
                    b"kettlecorn-package-builds-3",
                    &[],
                    |hash| {
                        bundle::hash_files(
                            hash,
                            files.iter().filter(|(path, _)| package_build_input(path)),
                        );
                    },
                )
            });
            let cached = entry.as_ref().and_then(|entry| entry.read::<()>());
            Ok::<_, Error>((files, entry, cached))
        })
        .await??;
        match (entry, cached) {
            (_, Some((cached, ()))) => Ok((files, Some(cached))),
            (None, None) => Ok((files, None)),
            (Some(entry), None) => {
                let builds = self.build_packages(packages, &files, options).await?;
                blocking(move || {
                    if let Some(builds) = &builds {
                        entry.write(builds, &());
                    }
                    (files, builds)
                })
                .await
            }
        }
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
        let job = ProjectJob {
            mode,
            files: inputs,
        };
        match Job::execute(self, &options.limits, job).await {
            Ok(compiled) => Ok(Some(compiled.output)),
            Err(Error::Application(error)) if error.is::<bundle::OutputLimit>() => Ok(None),
            Err(Error::Compile { .. } | Error::Execution(_)) => Ok(None),
            Err(error) => Err(error),
        }
    }
}

struct ProjectJob {
    mode: Mode,
    files: Files,
}

impl Operation for ProjectJob {
    const KIND: Kind = Kind::PROJECT;
    type Report = Report;
    type Output = Compiled;

    fn stage(&self, workspace: &Path) -> Result<Vec<u8>> {
        stage_sources(workspace, &self.files)?;
        let (mode, packages) = match &self.mode {
            Mode::Packages { packages } => ("packages", packages.copy_to(workspace)?),
            Mode::Project { packages, restore } => {
                std::fs::create_dir(workspace.join("restore"))?;
                if let Some(files) = restore {
                    bundle::write_files(&workspace.join("restore"), files)?;
                }
                ("project", packages.copy_to(workspace)?)
            }
        };
        Ok(serde_json::to_vec(
            &serde_json::json!({"packages": packages, "mode": mode}),
        )?)
    }

    fn collect(self, workspace: &Path, report: Report) -> Result<Compiled, Error> {
        report.into_compiled(workspace)
    }
}

pub(super) fn stage_sources(workspace: &Path, files: &Files) -> Result<()> {
    bundle::write_files(&workspace.join("src"), files)
}

/// What `Kettlecorn.ProjectCompiler` does with the project.
enum Mode {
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
