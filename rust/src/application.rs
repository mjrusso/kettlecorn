mod bundle;
mod inspect;
mod job;
mod reload;

use self::bundle::{Applications, Bundles, Files, Installed};
pub use self::inspect::{Call, CallReport, Instruction, ModuleCalls};
use self::job::Job;
pub use self::reload::{Purge, ReloadOptions, Reloaded};
use crate::engine::{CompilationCache, read_artifact, write_artifact};
use crate::{Error, Runtime};
use anyhow::{Context, Result, anyhow, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tempfile::TempDir;

/// OTP metadata for an application compiled from source.
#[derive(Clone, Debug, Deserialize)]
pub struct ApplicationSpec {
    pub name: String,
    pub version: String,
    /// Applications that must start before this one, including runtime libraries it uses.
    pub applications: Vec<String>,
    /// Optional OTP application callback module, such as `Elixir.MyApp.Application`.
    /// Its `start/2` receives an empty list as its argument.
    pub start_module: Option<String>,
}

/// Explicit inputs to an in-guest compilation.
#[derive(Clone, Debug)]
pub struct CompileRequest {
    pub application: ApplicationSpec,
    /// UTF-8 relative paths and contents. Accepts `.ex`, `.erl`, and `.hrl`.
    pub sources: BTreeMap<String, Vec<u8>>,
    /// Cooked or previously compiled bundle directories available on the compiler's code path.
    pub dependencies: Vec<PathBuf>,
}

/// Limits for each disposable guest that compiles or reads an application.
#[derive(Clone, Debug)]
pub struct GuestLimits {
    /// WebAssembly linear memory limit in bytes. Defaults to 512 MiB.
    pub max_memory: usize,
    /// Maximum guest execution time. Defaults to 30 seconds.
    pub max_lifetime: Duration,
    /// Execution fuel. Defaults to no limit; a limit makes the CPU budget independent
    /// of host load.
    pub max_fuel: Option<u64>,
}

impl Default for GuestLimits {
    fn default() -> Self {
        Self {
            max_memory: 512 * 1024 * 1024,
            max_lifetime: Duration::from_secs(30),
            max_fuel: None,
        }
    }
}

impl GuestLimits {
    fn check(&self) -> Result<(), Error> {
        if self.max_memory == 0 || self.max_lifetime.is_zero() || self.max_fuel == Some(0) {
            return Err(Error::InvalidOptions(anyhow!(
                "memory, lifetime, and fuel limits must be positive"
            )));
        }
        Ok(())
    }
}

/// Limits and cache policy for compilation.
#[derive(Clone, Debug, Default)]
pub struct CompileOptions {
    pub limits: GuestLimits,
    /// Return one [`CallReport`] per application, including dependencies. The bundle
    /// contains the stripped `.beam` files inspected for the reports. Stripping can
    /// change the digest. Builds with and without reports use separate cache entries.
    pub calls: bool,
    pub cache: ApplicationCache,
}

/// Where the compiler stores successful application artifacts.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum ApplicationCache {
    /// Use the per-user Kettlecorn cache.
    #[default]
    PerUser,
    Disabled,
    /// Use a private directory owned by the current user.
    Directory(PathBuf),
}

impl From<ApplicationCache> for CompilationCache {
    fn from(cache: ApplicationCache) -> Self {
        match cache {
            ApplicationCache::PerUser => Self::per_user("applications"),
            ApplicationCache::Disabled => Self::Disabled,
            ApplicationCache::Directory(path) => Self::Directory(path),
        }
    }
}

/// A diagnostic emitted by the guest's Elixir or Erlang compiler.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompileDiagnostic {
    pub severity: DiagnosticSeverity,
    pub file: Option<String>,
    pub line: Option<u32>,
    pub column: Option<u32>,
    pub message: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiagnosticSeverity {
    Warning,
    Error,
}

#[derive(Debug)]
pub enum CompileOutcome {
    Compiled {
        bundle: ApplicationBundle,
        diagnostics: Vec<CompileDiagnostic>,
        /// One report per application in the bundle, when calls were requested.
        calls: Option<Vec<CallReport>>,
    },
    Failed {
        diagnostics: Vec<CompileDiagnostic>,
    },
}

/// A private bundle directory ready for [`crate::VmOptions::app_dir`].
/// Keep the handle alive until the VM copies the directory during startup,
/// or [`persist`](Self::persist) it.
#[derive(Debug)]
pub struct ApplicationBundle {
    root: TempDir,
    digest: String,
}

impl ApplicationBundle {
    pub fn path(&self) -> &Path {
        self.root.path()
    }

    /// Hex SHA-256 of the bundle's file paths and contents when it was created.
    /// The same inputs compiled by another runtime can produce a different digest.
    pub fn digest(&self) -> &str {
        &self.digest
    }

    /// Copies the bundle to `destination`, a new private directory, and removes the
    /// temporary copy. Fails if `destination` exists.
    pub fn persist(self, destination: impl AsRef<Path>) -> Result<(), Error> {
        let destination = destination.as_ref();
        let copy = || {
            fs::DirBuilder::new()
                .mode(0o700)
                .create(destination)
                .with_context(|| format!("create {}", destination.display()))?;
            let written = bundle::read_tree(self.path())
                .and_then(|files| bundle::write_files(destination, &files));
            if written.is_err() {
                let _ = fs::remove_dir_all(destination);
            }
            written
        };
        copy().map_err(Error::Application)
    }
}

impl Runtime {
    /// Compiles an application in a disposable guest. Compiler diagnostics for source
    /// errors, and modules the reader refuses, are returned as [`CompileOutcome::Failed`].
    /// Call on a Tokio runtime with I/O and time enabled.
    pub async fn compile(
        &self,
        request: CompileRequest,
        options: CompileOptions,
    ) -> Result<CompileOutcome, Error> {
        options.limits.check()?;
        let runtime = self.clone();
        let limits = options.limits.clone();
        let plan = tokio::task::spawn_blocking(move || plan(&runtime, request, options))
            .await
            .map_err(|error| Error::Application(error.into()))??;
        let Staged { work, cache, job } = match plan {
            Plan::Cached(outcome) => return Ok(outcome),
            Plan::Run(staged) => *staged,
        };
        job.run().await.map_err(Error::Execution)?;
        let artifact = tokio::task::spawn_blocking(move || collect(&job))
            .await
            .context("join compiler result")
            .flatten()
            .map_err(Error::Application)?;
        let mut artifact = match artifact {
            Ok(artifact) => artifact,
            Err(failed) => return Ok(failed),
        };
        if work.calls {
            let name = work.application.name.clone();
            let mut beams = work.dependencies.beams();
            beams.insert(name.clone(), artifact.output);
            let mut inspection = inspect::inspect(self, beams, &limits)
                .await
                .map_err(Error::Execution)?;
            if !inspection.refused.is_empty() {
                return Ok(CompileOutcome::Failed {
                    diagnostics: inspection.refused.into_iter().map(refused).collect(),
                });
            }
            artifact.output = inspection.stripped.remove(&name).unwrap_or_default();
            artifact.dependencies = inspection.stripped;
            artifact.calls = Some(inspection.reports);
        }
        tokio::task::spawn_blocking(move || {
            if let Some(cache) = &cache {
                cache.write(&artifact);
            }
            work.publish(artifact)
        })
        .await
        .context("join bundle publication")
        .flatten()
        .map_err(Error::Application)
    }

    /// Inspects each application in a bundle. A separate guest reads stripped
    /// copies of the `.beam` files and leaves the bundle unchanged.
    /// To get a bundle containing the inspected files, compile with
    /// [`CompileOptions::calls`].
    pub async fn calls(
        &self,
        bundle: PathBuf,
        limits: GuestLimits,
    ) -> Result<Vec<CallReport>, Error> {
        limits.check()?;
        let runtime = self.clone();
        let beams = tokio::task::spawn_blocking(move || {
            let installed = Installed::read(runtime.directory()).map_err(Error::InvalidRuntime)?;
            let bundles = Bundles::load(&[bundle], &installed).map_err(Error::InvalidRequest)?;
            Ok::<_, Error>(bundles.beams())
        })
        .await
        .map_err(|error| Error::Application(error.into()))??;
        let inspection = inspect::inspect(self, beams, &limits)
            .await
            .map_err(Error::Execution)?;
        if let Some(refused) = inspection.refused.first() {
            return Err(Error::InvalidRequest(anyhow!(
                "the reader refused {}/{}: {}",
                refused.application,
                refused.file,
                refused.message
            )));
        }
        Ok(inspection.reports)
    }

    /// Combines cooked and compiled bundles with an OTP entry application that starts
    /// their entrypoints. Byte-identical shared dependencies are deduplicated.
    /// Configuration is applied in the order of the input bundles.
    pub async fn compose_bundles(
        &self,
        directories: Vec<PathBuf>,
    ) -> Result<ApplicationBundle, Error> {
        let runtime = self.clone();
        tokio::task::spawn_blocking(move || compose(&runtime, &directories))
            .await
            .map_err(|error| Error::Application(error.into()))?
    }
}

fn compose(runtime: &Runtime, directories: &[PathBuf]) -> Result<ApplicationBundle, Error> {
    let installed = Installed::read(runtime.directory()).map_err(Error::InvalidRuntime)?;
    Bundles::load(directories, &installed)
        .and_then(Bundles::compose)
        .map_err(Error::InvalidRequest)?
        .materialize(&installed.compatibility)
        .map_err(Error::Application)
}

struct ApplicationCacheEntry {
    directory: PathBuf,
    key: String,
    calls: bool,
}

impl ApplicationCacheEntry {
    fn read(&self) -> Option<Artifact> {
        let bytes = read_artifact(&self.directory, &self.key)?;
        let artifact: Artifact = serde_json::from_slice(&bytes).ok()?;
        artifact.validate().ok()?;
        (artifact.calls.is_some() == self.calls).then_some(artifact)
    }

    fn write(&self, artifact: &Artifact) {
        if let Ok(bytes) = serde_json::to_vec(artifact) {
            write_artifact(&self.directory, &self.key, &bytes);
        }
    }
}

struct CompileWork {
    application: ApplicationSpec,
    installed: Installed,
    input: Files,
    dependencies: Bundles,
    calls: bool,
}

impl CompileWork {
    fn new(request: CompileRequest, installed: Installed, calls: bool) -> Result<Self> {
        let CompileRequest {
            application,
            sources,
            dependencies,
        } = request;
        application.validate()?;
        let input = compiler_inputs(sources)?;
        let dependencies = Bundles::load(&dependencies, &installed)?;
        ensure!(
            !dependencies.applications.contains_key(&application.name)
                && !installed.has_application(&application.name),
            "application {} already exists in the dependencies or the runtime",
            application.name
        );
        bundle::module_owners(&dependencies.applications)?;
        Ok(Self {
            application,
            installed,
            input,
            dependencies,
            calls,
        })
    }

    fn publish(self, artifact: Artifact) -> Result<CompileOutcome> {
        let modules: Vec<&str> = artifact
            .output
            .keys()
            .filter_map(|name| bundle::module_name(name))
            .collect();
        let owners = bundle::module_owners(&self.dependencies.applications)?;
        let conflicts: Vec<_> = modules
            .iter()
            .filter_map(|module| {
                let owner = match (owners.get(module), self.installed.module_owner(module)) {
                    (Some(app), _) => format!("dependency {app}"),
                    (None, Some(app)) => format!("runtime application {app}"),
                    (None, None) => return None,
                };
                Some(CompileDiagnostic {
                    severity: DiagnosticSeverity::Error,
                    file: None,
                    line: None,
                    column: None,
                    message: format!("module {module} is already defined by {owner}"),
                })
            })
            .collect();
        if !conflicts.is_empty() {
            return Ok(CompileOutcome::Failed {
                diagnostics: conflicts.into_iter().chain(artifact.diagnostics).collect(),
            });
        }
        let resource = bundle::app_resource(&self.application, modules);
        let name = self.application.name;
        let files = artifact
            .output
            .into_iter()
            .chain([(format!("{name}.app"), resource)])
            .map(|(file, bytes)| (format!("ebin/{file}"), bytes))
            .collect();
        let mut dependencies = self.dependencies;
        dependencies.replace_beams(artifact.dependencies)?;
        let bundle = dependencies.with_entry(name, files)?;
        Ok(CompileOutcome::Compiled {
            bundle: bundle.materialize(&self.installed.compatibility)?,
            diagnostics: artifact.diagnostics,
            calls: artifact.calls,
        })
    }
}

impl ApplicationSpec {
    fn validate(&self) -> Result<()> {
        bundle::application_name(&self.name)?;
        ensure!(
            !self.version.is_empty() && self.version.len() <= 255,
            "application version must contain 1 through 255 bytes"
        );
        if let Some(module) = &self.start_module {
            ensure!(
                !module.is_empty() && module.chars().count() <= 255,
                "application start module must contain 1 through 255 characters"
            );
        }
        for dependency in &self.applications {
            bundle::application_name(dependency)?;
        }
        Ok(())
    }
}

fn compiler_inputs(sources: Files) -> Result<Files> {
    bundle::bounded(&sources)?;
    let mut erlang = Vec::new();
    let mut elixir = Vec::new();
    for path in sources.keys() {
        ensure!(bundle::relative_path(path), "invalid source path {path:?}");
        match path.rsplit_once('.').map(|(_, extension)| extension) {
            Some("erl") => erlang.push(path),
            Some("ex") => elixir.push(path),
            Some("hrl") => {}
            _ => anyhow::bail!("unsupported application source {path:?}"),
        }
    }
    ensure!(
        !erlang.is_empty() || !elixir.is_empty(),
        "provide at least one .ex or .erl source"
    );
    let manifest = serde_json::to_vec(&serde_json::json!({
        "erlang": erlang,
        "elixir": elixir,
    }))?;
    let mut input = Files::from([("request.json".into(), manifest)]);
    input.extend(
        sources
            .into_iter()
            .map(|(path, bytes)| (format!("src/{path}"), bytes)),
    );
    Ok(input)
}

fn cache_key(work: &CompileWork, runtime_digest: &[u8; 32]) -> String {
    let mut digest = Sha256::new();
    bundle::hash_bytes(&mut digest, b"kettlecorn-application-4");
    bundle::hash_bytes(&mut digest, &[u8::from(work.calls)]);
    bundle::hash_bytes(&mut digest, runtime_digest);
    bundle::hash_files(&mut digest, &work.input);
    let ApplicationSpec {
        name,
        version,
        applications,
        start_module,
    } = &work.application;
    bundle::hash_bytes(&mut digest, name.as_bytes());
    bundle::hash_bytes(&mut digest, version.as_bytes());
    digest.update((applications.len() as u64).to_be_bytes());
    for application in applications {
        bundle::hash_bytes(&mut digest, application.as_bytes());
    }
    digest.update([u8::from(start_module.is_some())]);
    bundle::hash_bytes(
        &mut digest,
        start_module.as_deref().unwrap_or("").as_bytes(),
    );
    work.dependencies.hash(&mut digest);
    format!("{:x}", digest.finalize())
}

#[derive(Deserialize)]
struct Report {
    ok: bool,
    diagnostics: Vec<CompileDiagnostic>,
}

#[derive(Serialize, Deserialize)]
struct Artifact {
    output: Files,
    /// The dependencies' stripped `.beam` files, by application, when calls were read.
    dependencies: Applications,
    diagnostics: Vec<CompileDiagnostic>,
    calls: Option<Vec<CallReport>>,
}

impl Artifact {
    /// The launcher writes the `.app` file. Accepting one from the compiler guest
    /// would let compile-time code override `mod`, `applications`, or `env`.
    fn validate(&self) -> Result<()> {
        for name in self.output.keys() {
            ensure!(
                bundle::relative_path(name)
                    && bundle::module_name(name)
                        .is_some_and(|module| (1..=255).contains(&module.chars().count())),
                "unexpected compiler output {name:?}"
            );
        }
        Ok(())
    }
}

enum Plan {
    Cached(CompileOutcome),
    Run(Box<Staged>),
}

struct Staged {
    work: CompileWork,
    cache: Option<ApplicationCacheEntry>,
    job: Job,
}

fn plan(
    runtime: &Runtime,
    request: CompileRequest,
    options: CompileOptions,
) -> Result<Plan, Error> {
    let installed = Installed::read(runtime.directory()).map_err(Error::InvalidRuntime)?;
    let work =
        CompileWork::new(request, installed, options.calls).map_err(Error::InvalidRequest)?;
    let cache = match CompilationCache::from(options.cache) {
        CompilationCache::Disabled => None,
        CompilationCache::Directory(directory) => {
            let digest = runtime
                .application_digest()
                .map_err(Error::InvalidRuntime)?;
            Some(ApplicationCacheEntry {
                directory,
                key: cache_key(&work, &digest),
                calls: work.calls,
            })
        }
    };
    if let Some(artifact) = cache.as_ref().and_then(ApplicationCacheEntry::read) {
        return work
            .publish(artifact)
            .map(Plan::Cached)
            .map_err(Error::Application);
    }
    let job = Job::stage(
        runtime,
        ("compiler", "Elixir.Kettlecorn.Compiler", "compile"),
        &options.limits,
        |workspace| {
            bundle::write_files(workspace, &work.input)?;
            for (app, files) in &work.dependencies.applications {
                bundle::write_files(&workspace.join("lib").join(app), files)?;
            }
            Ok(())
        },
    )
    .map_err(Error::Preparation)?;
    Ok(Plan::Run(Box::new(Staged { work, cache, job })))
}

/// The compiled artifact, or the compiler's failure diagnostics.
fn collect(job: &Job) -> Result<Result<Artifact, CompileOutcome>> {
    let workspace = job.workspace()?;
    let report: Report = serde_json::from_slice(&bundle::read_regular(
        &workspace.join("report.json"),
        1024 * 1024,
    )?)?;
    if !report.ok {
        return Ok(Err(CompileOutcome::Failed {
            diagnostics: report.diagnostics,
        }));
    }
    let artifact = Artifact {
        output: bundle::read_tree(&workspace.join("output"))?,
        dependencies: Applications::new(),
        diagnostics: report.diagnostics,
        calls: None,
    };
    artifact.validate()?;
    Ok(Ok(artifact))
}

fn refused(refused: inspect::Refused) -> CompileDiagnostic {
    CompileDiagnostic {
        severity: DiagnosticSeverity::Error,
        file: Some(refused.file),
        line: None,
        column: None,
        message: refused.message,
    }
}
