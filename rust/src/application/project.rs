use super::artifact::{Built, CacheEntry};
use super::bundle::{self, BundleImage, Files};
use super::job::{Access, Job};
use super::{
    ApplicationCache, CompileDiagnostic, CompileOutcome, DiagnosticSeverity, GuestLimits, Report,
    blocking,
};
use crate::engine::runtime_applications::RuntimeApplications;
use crate::engine::{NetworkAccess, NetworkRules, read_artifact, write_artifact};
use crate::{Error, Runtime};
use anyhow::{Context, Result, anyhow, ensure};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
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
            limits: GuestLimits {
                max_memory: 1024 * 1024 * 1024,
                max_lifetime: Duration::from_secs(300),
                max_fuel: None,
            },
            calls: false,
            cache: ApplicationCache::PerUser,
            reuse_package_builds: false,
            package_directory: None,
            packages: ApplicationCache::PerUser,
            download: true,
        }
    }
}

/// The result of [`Runtime::lock_project`].
#[derive(Debug)]
pub enum LockOutcome {
    /// The contents of the new `mix.lock`, for the caller to write.
    Locked { lock: Vec<u8> },
    /// `mix.exs` could not be read, or the requirements could not be resolved.
    Failed { diagnostics: Vec<CompileDiagnostic> },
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
    ) -> Result<CompileOutcome, Error> {
        options.limits.check()?;
        let runtime = self.clone();
        let Prepared {
            installed,
            cache,
            builds,
            files,
        } = {
            let options = options.clone();
            match blocking(move || prepare(&runtime, request, &options)).await?? {
                Prepare::Cached(outcome) => return Ok(outcome),
                Prepare::Run(prepared) => prepared,
            }
        };

        let packages = match self.packages(&files, &options).await? {
            Ok(packages) => packages,
            Err(diagnostic) => return Ok(failed(diagnostic)),
        };
        let (restore, unsaved) = match builds {
            Some(entry) if !packages.is_empty() => {
                let cached = {
                    let entry = entry.clone();
                    blocking(move || entry.read()).await?
                };
                match cached {
                    Some(builds) => (builds, None),
                    None => match self.build_packages(&packages, &files, &options).await {
                        Some(builds) => (builds.clone(), Some((entry, builds))),
                        None => (Files::new(), None),
                    },
                }
            }
            _ => (Files::new(), None),
        };
        let mode = Mode::Project { packages, restore };
        let compiled = match self.mix_job(mode, files, &options).await? {
            Ok(compiled) => compiled,
            Err(diagnostics) => return Ok(CompileOutcome::Failed { diagnostics }),
        };
        let built = Built {
            image: BundleImage::from_files(compiled.output).map_err(Error::Application)?,
            diagnostics: compiled.diagnostics,
        };
        let outcome = self
            .finish(built, installed, options.calls, &options.limits, cache)
            .await?;
        if let (CompileOutcome::Compiled { .. }, Some((entry, builds))) = (&outcome, unsaved) {
            blocking(move || entry.write(&builds)).await?;
        }
        Ok(outcome)
    }

    /// Compiles the locked packages in a guest that sees only the project files their
    /// cache key covers, and returns each package's Mix build directory as
    /// `<app>/...`. None if that guest fails in any way or its builds exceed the
    /// bundle limit; the project's own build then compiles the packages.
    async fn build_packages(
        &self,
        packages: &[(Package, Vec<u8>)],
        files: &Files,
        options: &ProjectOptions,
    ) -> Option<Files> {
        let inputs = files
            .iter()
            .filter(|(path, _)| package_build_input(path))
            .map(|(path, bytes)| (path.clone(), bytes.clone()))
            .collect();
        let mode = Mode::Packages {
            packages: packages.to_vec(),
        };
        match self.mix_job(mode, inputs, options).await {
            Ok(Ok(compiled)) => Some(compiled.output),
            _ => None,
        }
    }

    /// Resolves the Hex dependencies of a Mix project's production build into a new
    /// `mix.lock` with Hex's solver. A guest with no grants reads the
    /// requirements from `mix.exs`. Another guest, whose HTTP grant reaches only
    /// repo.hex.pm and which runs no project or package code, solves them with
    /// Hex's solver over the signed registry and downloads the chosen packages into
    /// the package cache. Returns the new lock's contents and writes nothing to the
    /// project. The caller writes `mix.lock`. Resolving requires network access
    /// and [`ProjectOptions::download`]. To build offline, pass an existing
    /// lock to [`Runtime::compile_project`] with downloads disabled.
    pub async fn lock_project(
        &self,
        request: ProjectRequest,
        options: ProjectOptions,
    ) -> Result<LockOutcome, Error> {
        options.limits.check()?;
        if !options.download {
            return Err(Error::InvalidOptions(anyhow!(
                "resolving dependencies downloads from repo.hex.pm"
            )));
        }
        let files = request.files;
        check_files(&files).map_err(Error::InvalidRequest)?;
        let lock = files.get("mix.lock").cloned();
        let output = match self.mix_job(Mode::Requirements, files, &options).await? {
            Ok(compiled) => compiled.output,
            Err(diagnostics) => return Ok(LockOutcome::Failed { diagnostics }),
        };
        let requirements = output
            .get("requirements.json")
            .context("the guest did not write requirements.json")
            .and_then(|json| Ok(serde_json::from_slice::<Vec<Requirement>>(json)?))
            .and_then(|requirements| {
                ensure!(requirements.len() <= 1024, "too many dependencies");
                requirements.iter().try_for_each(Requirement::validate)?;
                Ok(requirements)
            })
            .map_err(Error::Application)?;

        let (lock, downloaded) = match self.resolve(&options.limits, lock, requirements).await? {
            Ok(resolved) => resolved,
            Err(error) => {
                return Ok(LockOutcome::Failed {
                    diagnostics: vec![lock_diagnostic(error)],
                });
            }
        };
        if let Some(directory) = options.packages.clone().directory("packages") {
            blocking(move || {
                for (name, tarball) in downloaded {
                    let checksum = format!("{:x}", Sha256::digest(&tarball));
                    if name == format!("{checksum}.tar") {
                        write_artifact(&directory, &checksum, &tarball);
                    }
                }
            })
            .await?;
        }
        Ok(LockOutcome::Locked {
            lock: lock.into_bytes(),
        })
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
        let listed = match self.plan(&options.limits, lock).await? {
            Ok(packages) => packages,
            Err(error) => return Ok(Err(lock_diagnostic(error))),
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
            return Ok(Err(lock_diagnostic(format!(
                "not in the package directory or cache, and downloads are off: {}",
                names.join(", ")
            ))));
        }

        let mut output = match self.download(&options.limits, &missing).await? {
            Ok(output) => output,
            Err(error) => return Ok(Err(lock_diagnostic(error))),
        };
        for package in missing {
            let tarball = output
                .remove(&format!("{}.tar", package.checksum))
                .filter(|tarball| package.matches(tarball))
                .ok_or_else(|| Error::Execution(anyhow!("{package} was not downloaded")))?;
            if let Some(dir) = &store {
                write_artifact(dir, &package.checksum, &tarball);
            }
            found.push((package, tarball));
        }
        Ok(Ok(found))
    }

    /// The Hex packages a lock pins, read in a guest with no grants or tools.
    async fn plan(
        &self,
        limits: &GuestLimits,
        lock: Vec<u8>,
    ) -> Result<Result<Vec<Package>, String>, Error> {
        #[derive(Deserialize)]
        struct Planned {
            packages: Vec<Package>,
        }
        let request = serde_json::json!({"action": "plan"});
        let (reply, _) = self
            .packages_job::<Planned>(limits, Access::default(), Some(lock), request)
            .await?;
        Ok(reply.map(|planned| planned.packages))
    }

    /// Downloads `packages` from repo.hex.pm, as `<checksum>.tar` files, in a guest
    /// that reaches only repo.hex.pm.
    async fn download(
        &self,
        limits: &GuestLimits,
        packages: &[Package],
    ) -> Result<Result<Files, String>, Error> {
        #[derive(Deserialize)]
        struct Downloaded {}
        let access = Access {
            http: NetworkAccess::Only(hex_rules()),
            ..Access::default()
        };
        let request = serde_json::json!({"action": "download", "packages": packages});
        let (reply, files) = self
            .packages_job::<Downloaded>(limits, access, None, request)
            .await?;
        Ok(reply.map(|Downloaded {}| files))
    }

    /// Solves `requirements` with Hex's solver in a guest that reaches only
    /// repo.hex.pm, and returns the new lock and the packages it downloaded.
    async fn resolve(
        &self,
        limits: &GuestLimits,
        lock: Option<Vec<u8>>,
        requirements: Vec<Requirement>,
    ) -> Result<Result<(String, Files), String>, Error> {
        #[derive(Deserialize)]
        struct Resolved {
            lock: String,
        }
        let access = Access {
            http: NetworkAccess::Only(hex_rules()),
            tools: &["hex_core", "hex_solver"],
        };
        let request = serde_json::json!({"action": "resolve", "requirements": requirements});
        let (reply, files) = self
            .packages_job::<Resolved>(limits, access, lock, request)
            .await?;
        Ok(reply.map(|resolved| (resolved.lock, files)))
    }

    /// Runs `Kettlecorn.Packages` and returns its reply and the files it wrote.
    async fn packages_job<T: DeserializeOwned + Send + 'static>(
        &self,
        limits: &GuestLimits,
        access: Access,
        lock: Option<Vec<u8>>,
        request: serde_json::Value,
    ) -> Result<(Result<T, String>, Files), Error> {
        let runtime = self.clone();
        let limits = limits.clone();
        let job = blocking(move || {
            Job::stage(
                &runtime,
                ("packages", "Elixir.Kettlecorn.Packages", "packages"),
                &limits,
                access,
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
            let reply: Reply<T> = serde_json::from_slice(&bundle::read_regular(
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
            let reply = match reply {
                Reply::Ok(value) => Ok(value),
                Reply::Error(error) => Err(error),
            };
            Ok((reply, files))
        })
        .await?
        .map_err(Error::Application)
    }

    /// Runs `Kettlecorn.ProjectCompiler` over the whole project in a guest with no
    /// grants, and returns its output and diagnostics.
    async fn mix_job(
        &self,
        mode: Mode,
        files: Files,
        options: &ProjectOptions,
    ) -> Result<Result<Compiled, Vec<CompileDiagnostic>>, Error> {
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
                    tools: &["mix"],
                    ..Access::default()
                },
                |workspace| {
                    bundle::write_files(&workspace.join("src"), &files)?;
                    std::fs::create_dir(workspace.join("packages"))?;
                    let (name, packages) = match &mode {
                        Mode::Requirements => ("requirements", &[][..]),
                        Mode::Packages { packages } => ("packages", &packages[..]),
                        Mode::Project { packages, restore } => {
                            std::fs::create_dir(workspace.join("restore"))?;
                            bundle::write_files(&workspace.join("restore"), restore)?;
                            ("project", &packages[..])
                        }
                    };
                    for (package, tarball) in packages {
                        let file = format!("{}.tar", package.checksum);
                        std::fs::write(workspace.join("packages").join(file), tarball)?;
                    }
                    let listed: Vec<_> = packages.iter().map(|(package, _)| package).collect();
                    let request = serde_json::json!({"packages": listed, "mode": name});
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
            let report: Report = serde_json::from_slice(&bundle::read_regular(
                &workspace.join("report.json"),
                1024 * 1024,
            )?)?;
            if !report.ok {
                return Ok(Err(report.diagnostics));
            }
            Ok(Ok(Compiled {
                output: bundle::read_tree(&workspace.join("output"))?,
                diagnostics: report.diagnostics,
            }))
        })
        .await?
        .map_err(Error::Application)
    }
}

/// What `Kettlecorn.ProjectCompiler` does with the project.
enum Mode {
    /// Write the Hex dependencies of the prod build, for the resolver.
    Requirements,
    /// Compile only the packages.
    Packages { packages: Vec<(Package, Vec<u8>)> },
    /// Compile the project and its packages, starting from earlier package builds.
    Project {
        packages: Vec<(Package, Vec<u8>)>,
        restore: Files,
    },
}

/// The project compiler's output: the requirements, the package builds, or the
/// bundle.
struct Compiled {
    output: Files,
    diagnostics: Vec<CompileDiagnostic>,
}

/// A `Kettlecorn.Packages` report.
#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Reply<T> {
    Ok(T),
    Error(String),
}

fn check_files(files: &Files) -> Result<()> {
    bundle::bounded(files)?;
    for path in files.keys() {
        ensure!(bundle::relative_path(path), "invalid project path {path:?}");
    }
    ensure!(files.contains_key("mix.exs"), "the project has no mix.exs");
    Ok(())
}

/// The only destination of the guests that download packages.
fn hex_rules() -> NetworkRules {
    NetworkRules::new(["repo.hex.pm:443".parse().expect("valid rule")]).expect("one rule")
}

/// A dependency of the project's prod build, as the project's `mix.exs` declares
/// it. Read in a guest that ran project code; checked before the resolver gets it.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Requirement {
    app: String,
    package: String,
    requirement: String,
    #[serde(rename = "override")]
    overrides: bool,
}

impl Requirement {
    fn validate(&self) -> Result<()> {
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

/// The project files that package builds see and are cached by. Code in `lib/` and
/// `src/` belongs to the project, which its packages cannot use.
fn package_build_input(path: &str) -> bool {
    !path.starts_with("lib/") && !path.starts_with("src/")
}

enum Prepare {
    Cached(CompileOutcome),
    Run(Prepared),
}

struct Prepared {
    installed: Arc<RuntimeApplications>,
    cache: Option<CacheEntry>,
    builds: Option<BuildsEntry>,
    files: Files,
}

fn prepare(
    runtime: &Runtime,
    request: ProjectRequest,
    options: &ProjectOptions,
) -> Result<Prepare, Error> {
    let files = request.files;
    check_files(&files).map_err(Error::InvalidRequest)?;
    let installed = runtime.runtime_applications()?;
    let Some(directory) = options.cache.clone().directory("applications") else {
        return Ok(Prepare::Run(Prepared {
            installed,
            cache: None,
            builds: None,
            files,
        }));
    };
    let runtime_digest = runtime
        .application_digest()
        .map_err(Error::InvalidRuntime)?;
    let key = |kind: &[u8], flags: &[u8], files: &mut dyn Iterator<Item = (&String, &Vec<u8>)>| {
        let mut digest = Sha256::new();
        bundle::hash_bytes(&mut digest, kind);
        bundle::hash_bytes(&mut digest, flags);
        bundle::hash_bytes(&mut digest, &runtime_digest);
        for (name, bytes) in files {
            bundle::hash_bytes(&mut digest, name.as_bytes());
            bundle::hash_bytes(&mut digest, bytes);
        }
        format!("{:x}", digest.finalize())
    };
    let cache = CacheEntry {
        directory: directory.clone(),
        key: key(
            b"kettlecorn-project-5",
            &[
                u8::from(options.calls),
                u8::from(options.reuse_package_builds),
            ],
            &mut files.iter(),
        ),
    };
    if let Some(outcome) = cache.read(&installed) {
        return Ok(Prepare::Cached(outcome));
    }
    let builds = options.reuse_package_builds.then(|| {
        let mut inputs = files.iter().filter(|(path, _)| package_build_input(path));
        BuildsEntry {
            directory,
            key: key(b"kettlecorn-package-builds-2", &[], &mut inputs),
        }
    });
    Ok(Prepare::Run(Prepared {
        installed,
        cache: Some(cache),
        builds,
        files,
    }))
}

/// Where a project's package builds are cached.
#[derive(Clone)]
struct BuildsEntry {
    directory: PathBuf,
    key: String,
}

impl BuildsEntry {
    fn read(&self) -> Option<Files> {
        serde_json::from_slice(&read_artifact(&self.directory, &self.key)?).ok()
    }

    fn write(&self, builds: &Files) {
        if let Ok(bytes) = serde_json::to_vec(builds) {
            write_artifact(&self.directory, &self.key, &bytes);
        }
    }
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

fn lock_diagnostic(message: String) -> CompileDiagnostic {
    CompileDiagnostic {
        severity: DiagnosticSeverity::Error,
        file: Some("mix.lock".into()),
        line: None,
        column: None,
        message,
    }
}

fn failed(diagnostic: CompileDiagnostic) -> CompileOutcome {
    CompileOutcome::Failed {
        diagnostics: vec![diagnostic],
    }
}
