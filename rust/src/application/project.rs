use super::artifact::{Built, CacheEntry};
use super::bundle::{self, BundleImage, Files, Installed};
use super::job::{Access, Job};
use super::{
    ApplicationCache, CompileDiagnostic, CompileOutcome, DiagnosticSeverity, GuestLimits, Report,
    blocking,
};
use crate::engine::{NetworkAccess, NetworkRules, read_artifact, write_artifact};
use crate::{Error, Runtime};
use anyhow::{Context, Result, anyhow, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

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
            for name in ["mix.exs", "mix.lock"] {
                let path = directory.join(name);
                if path.symlink_metadata().is_ok() {
                    files.insert(name.into(), bundle::read_regular(&path, bundle::MAX_BYTES)?);
                }
            }
            for subdirectory in ["config", "include", "lib", "priv", "src"] {
                let path = directory.join(subdirectory);
                if path.is_dir() {
                    for (name, bytes) in bundle::read_tree(&path)? {
                        files.insert(format!("{subdirectory}/{name}"), bytes);
                    }
                }
            }
            Ok(Self { files })
        };
        read().map_err(Error::InvalidRequest)
    }
}

/// Limits, caches, and download policy for [`Runtime::compile_project`].
#[derive(Clone, Debug)]
pub struct ProjectOptions {
    /// Limits for each guest. The default allows 1 GiB and five minutes, since
    /// a project compiles its dependencies too.
    pub limits: GuestLimits,
    /// Also report the calls of every application in the bundle, as
    /// [`super::CompileOptions::calls`] does for one.
    pub calls: bool,
    /// Where compiled projects are cached.
    pub cache: ApplicationCache,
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
            limits: GuestLimits {
                max_memory: 1024 * 1024 * 1024,
                max_lifetime: Duration::from_secs(300),
                max_fuel: None,
            },
            calls: false,
            cache: ApplicationCache::PerUser,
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
    /// checksum in the lock.
    /// Call on a Tokio runtime with I/O and time enabled.
    pub async fn compile_project(
        &self,
        request: ProjectRequest,
        options: ProjectOptions,
    ) -> Result<CompileOutcome, Error> {
        options.limits.check()?;
        let runtime = self.clone();
        let (cache, installed, files) = {
            let options = options.clone();
            match blocking(move || prepare(&runtime, request, &options)).await?? {
                Prepared::Cached(outcome) => return Ok(outcome),
                Prepared::Run {
                    cache,
                    installed,
                    files,
                } => (cache, installed, files),
            }
        };

        let packages = match self.packages(&files, &options).await? {
            Ok(packages) => packages,
            Err(diagnostic) => return Ok(failed(diagnostic)),
        };
        let built = match self.build(files, packages, &options).await? {
            Ok(built) => built,
            Err(outcome) => return Ok(outcome),
        };
        self.finish(built, installed, options.calls, &options.limits, cache)
            .await
    }

    /// The locked packages and their tarballs, from the package directory, the
    /// package cache, or downloaded, or a diagnostic for the lock.
    async fn packages(
        &self,
        files: &Files,
        options: &ProjectOptions,
    ) -> Result<Result<Vec<(Package, Vec<u8>)>, CompileDiagnostic>, Error> {
        let Some(lock) = files.get("mix.lock").cloned() else {
            return Ok(Ok(Vec::new()));
        };
        let (plan, _) = self
            .packages_job(
                &options.limits,
                NetworkAccess::Denied,
                Some(lock),
                serde_json::json!({"action": "plan"}),
            )
            .await?;
        let listed = match plan {
            PackagesReport {
                ok: true,
                packages: Some(packages),
                ..
            } => packages,
            report => return Ok(Err(lock_diagnostic(report.error))),
        };
        for package in &listed {
            package.validate().map_err(Error::Application)?;
        }

        let store = options.packages.clone().directory("packages");
        let (mut found, missing) = {
            let store = store.clone();
            let local = options.package_directory.clone();
            blocking(move || {
                let mut found = Vec::new();
                let mut missing = Vec::new();
                for package in listed {
                    let local = || {
                        let file = format!("{}-{}.tar", package.name, package.version);
                        let path = local.as_deref()?.join(file);
                        let metadata = std::fs::metadata(&path).ok()?;
                        (metadata.is_file() && metadata.len() <= bundle::MAX_BYTES)
                            .then(|| std::fs::read(&path).ok())
                            .flatten()
                    };
                    let cached = || read_artifact(store.as_deref()?, &package.checksum);
                    match [local(), cached()]
                        .into_iter()
                        .flatten()
                        .find(|tarball| package.matches(tarball))
                    {
                        Some(tarball) => found.push((package, tarball)),
                        None => missing.push(package),
                    }
                }
                (found, missing)
            })
            .await?
        };
        if missing.is_empty() {
            return Ok(Ok(found));
        }
        if !options.download {
            let names: Vec<_> = missing.iter().map(Package::to_string).collect();
            return Ok(Err(lock_diagnostic(Some(format!(
                "not in the package directory or cache, and downloads are off: {}",
                names.join(", ")
            )))));
        }

        let hex =
            NetworkRules::new(["repo.hex.pm:443".parse().expect("valid rule")]).expect("one rule");
        let (report, output) = self
            .packages_job(
                &options.limits,
                NetworkAccess::Only(hex),
                None,
                serde_json::json!({"action": "download", "packages": missing}),
            )
            .await?;
        if !report.ok {
            return Ok(Err(lock_diagnostic(report.error)));
        }
        for package in missing {
            let tarball = output
                .get(&format!("{}.tar", package.checksum))
                .filter(|tarball| package.matches(tarball))
                .cloned()
                .ok_or_else(|| Error::Execution(anyhow!("{package} was not downloaded")))?;
            if let Some(dir) = &store {
                write_artifact(dir, &package.checksum, &tarball);
            }
            found.push((package, tarball));
        }
        Ok(Ok(found))
    }

    /// Runs `Kettlecorn.Packages` and returns its report and downloaded files.
    async fn packages_job(
        &self,
        limits: &GuestLimits,
        http: NetworkAccess,
        lock: Option<Vec<u8>>,
        request: serde_json::Value,
    ) -> Result<(PackagesReport, Files), Error> {
        let runtime = self.clone();
        let limits = limits.clone();
        let job = blocking(move || {
            Job::stage(
                &runtime,
                ("packages", "Elixir.Kettlecorn.Packages", "packages"),
                &limits,
                Access { http, mix: false },
                |workspace| {
                    if let Some(lock) = lock {
                        std::fs::write(workspace.join("mix.lock"), lock)?;
                    }
                    std::fs::write(
                        workspace.join("request.json"),
                        serde_json::to_vec(&request)?,
                    )?;
                    Ok(())
                },
            )
        })
        .await?
        .map_err(Error::Preparation)?;
        job.run().await.map_err(Error::Execution)?;
        blocking(move || {
            let workspace = job.workspace()?;
            let report = serde_json::from_slice(&bundle::read_regular(
                &workspace.join("report.json"),
                1024 * 1024,
            )?)
            .context("parse packages report")?;
            let output = workspace.join("output");
            let files = if output.symlink_metadata().is_ok() {
                bundle::read_tree(&output)?
            } else {
                Files::new()
            };
            Ok((report, files))
        })
        .await?
        .map_err(Error::Application)
    }

    /// Compiles the project in a guest with Mix and reads its bundle.
    async fn build(
        &self,
        files: Files,
        packages: Vec<(Package, Vec<u8>)>,
        options: &ProjectOptions,
    ) -> Result<Result<Built, CompileOutcome>, Error> {
        let runtime = self.clone();
        let limits = options.limits.clone();
        let job = blocking(move || {
            Job::stage(
                &runtime,
                (
                    "project compiler",
                    "Elixir.Kettlecorn.ProjectCompiler",
                    "project",
                ),
                &limits,
                Access {
                    mix: true,
                    ..Access::default()
                },
                |workspace| {
                    bundle::write_files(&workspace.join("src"), &files)?;
                    std::fs::create_dir(workspace.join("packages"))?;
                    for (package, tarball) in &packages {
                        let name = format!("{}.tar", package.checksum);
                        std::fs::write(workspace.join("packages").join(name), tarball)?;
                    }
                    let listed: Vec<_> = packages.iter().map(|(package, _)| package).collect();
                    let request = serde_json::json!({"packages": listed});
                    std::fs::write(
                        workspace.join("request.json"),
                        serde_json::to_vec(&request)?,
                    )?;
                    Ok(())
                },
            )
        })
        .await?
        .map_err(Error::Preparation)?;
        job.run().await.map_err(Error::Execution)?;
        let collected = blocking(move || {
            let workspace = job.workspace()?;
            let report: Report = serde_json::from_slice(&bundle::read_regular(
                &workspace.join("report.json"),
                1024 * 1024,
            )?)?;
            if !report.ok {
                return Ok(Err(report.diagnostics));
            }
            let files = bundle::read_tree(&workspace.join("output"))?;
            Ok(Ok((files, report.diagnostics)))
        })
        .await?
        .map_err(Error::Application)?;
        let (files, diagnostics) = match collected {
            Ok(built) => built,
            Err(diagnostics) => return Ok(Err(CompileOutcome::Failed { diagnostics })),
        };
        Ok(Ok(Built {
            image: BundleImage::from_files(files).map_err(Error::Application)?,
            diagnostics,
        }))
    }
}

enum Prepared {
    Cached(CompileOutcome),
    Run {
        cache: Option<CacheEntry>,
        installed: Installed,
        files: Files,
    },
}

fn prepare(
    runtime: &Runtime,
    request: ProjectRequest,
    options: &ProjectOptions,
) -> Result<Prepared, Error> {
    let files = request.files;
    let check = || {
        bundle::bounded(&files)?;
        for path in files.keys() {
            ensure!(bundle::relative_path(path), "invalid project path {path:?}");
        }
        ensure!(files.contains_key("mix.exs"), "the project has no mix.exs");
        Ok(())
    };
    check().map_err(Error::InvalidRequest)?;
    let installed = Installed::read(runtime.directory()).map_err(Error::InvalidRuntime)?;
    let cache = match options.cache.clone().directory("applications") {
        Some(directory) => {
            let runtime_digest = runtime
                .application_digest()
                .map_err(Error::InvalidRuntime)?;
            let mut digest = Sha256::new();
            bundle::hash_bytes(&mut digest, b"kettlecorn-project-2");
            bundle::hash_bytes(&mut digest, &[u8::from(options.calls)]);
            bundle::hash_bytes(&mut digest, &runtime_digest);
            bundle::hash_files(&mut digest, &files);
            Some(CacheEntry {
                directory,
                key: format!("{:x}", digest.finalize()),
            })
        }
        None => None,
    };
    if let Some(outcome) = cache.as_ref().and_then(|cache| cache.read(&installed)) {
        return Ok(Prepared::Cached(outcome));
    }
    Ok(Prepared::Run {
        cache,
        installed,
        files,
    })
}

/// A locked Hex package: its application name, which is the lock's key, and the
/// package's name, version, and checksum.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct Package {
    app: String,
    name: String,
    version: String,
    checksum: String,
}

impl Package {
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

#[derive(Deserialize)]
struct PackagesReport {
    ok: bool,
    packages: Option<Vec<Package>>,
    error: Option<String>,
}

fn diagnostic(file: Option<&str>, message: String) -> CompileDiagnostic {
    CompileDiagnostic {
        severity: DiagnosticSeverity::Error,
        file: file.map(str::to_owned),
        line: None,
        column: None,
        message,
    }
}

fn lock_diagnostic(error: Option<String>) -> CompileDiagnostic {
    diagnostic(
        Some("mix.lock"),
        error.unwrap_or_else(|| "cannot read mix.lock".into()),
    )
}

fn failed(diagnostic: CompileDiagnostic) -> CompileOutcome {
    CompileOutcome::Failed {
        diagnostics: vec![diagnostic],
    }
}
