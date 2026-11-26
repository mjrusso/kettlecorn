mod bundle;

use self::bundle::{Applications, Bundles, Files, Installed};
use crate::engine::{
    Cancellation, CompilationCache, ExecutionOutcome, GuestOptions, Mode, PreparedRuntime,
    RootOptions, read_artifact, streams::Streams, write_artifact,
};
use crate::{Error, Runtime};
use anyhow::{Context, Result, anyhow, bail, ensure};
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

/// Limits and cache policy for a disposable compiler VM.
#[derive(Clone, Debug)]
pub struct CompileOptions {
    pub max_memory: usize,
    pub max_lifetime: Duration,
    /// Execution fuel for the compiler VM. Defaults to no limit; a limit makes the
    /// compiler's CPU budget independent of host load.
    pub max_fuel: Option<u64>,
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

impl Default for CompileOptions {
    fn default() -> Self {
        Self {
            max_memory: 512 * 1024 * 1024,
            max_lifetime: Duration::from_secs(30),
            max_fuel: None,
            cache: ApplicationCache::PerUser,
        }
    }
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
    /// errors are returned as [`CompileOutcome::Failed`]. All limits must be positive.
    /// Call on a Tokio runtime with I/O and time enabled.
    pub async fn compile(
        &self,
        request: CompileRequest,
        options: CompileOptions,
    ) -> Result<CompileOutcome, Error> {
        if options.max_memory == 0 || options.max_lifetime.is_zero() || options.max_fuel == Some(0)
        {
            return Err(Error::InvalidOptions(anyhow!(
                "compiler memory, lifetime, and fuel limits must be positive"
            )));
        }
        let runtime = self.clone();
        let plan =
            tokio::task::spawn_blocking(move || CompilerVm::prepare(&runtime, request, options))
                .await
                .map_err(|error| Error::Application(error.into()))??;
        let vm = match plan {
            Plan::Cached(outcome) => return Ok(outcome),
            Plan::Run(vm) => vm,
        };
        vm.run().await.map_err(Error::Execution)?;
        tokio::task::spawn_blocking(move || vm.finish())
            .await
            .context("join compiler result")
            .flatten()
            .map_err(Error::Application)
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
}

impl ApplicationCacheEntry {
    fn read(&self) -> Option<Artifact> {
        let bytes = read_artifact(&self.directory, &self.key)?;
        let artifact: Artifact = serde_json::from_slice(&bytes).ok()?;
        artifact.validate().ok()?;
        Some(artifact)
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
}

impl CompileWork {
    fn new(request: CompileRequest, installed: Installed) -> Result<Self> {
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
        let bundle = self.dependencies.with_entry(name, files)?;
        Ok(CompileOutcome::Compiled {
            bundle: bundle.materialize(&self.installed.compatibility)?,
            diagnostics: artifact.diagnostics,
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

fn cache_key(runtime_digest: &[u8; 32], work: &CompileWork) -> String {
    let mut digest = Sha256::new();
    bundle::hash_bytes(&mut digest, b"kettlecorn-application-3");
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
    diagnostics: Vec<CompileDiagnostic>,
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
    Run(Box<CompilerVm>),
}

struct CompilerVm {
    work: CompileWork,
    cache: Option<ApplicationCacheEntry>,
    root: TempDir,
    guest: GuestOptions,
    prepared: PreparedRuntime,
}

impl CompilerVm {
    fn prepare(
        runtime: &Runtime,
        request: CompileRequest,
        mut options: CompileOptions,
    ) -> Result<Plan, Error> {
        let installed = Installed::read(runtime.directory()).map_err(Error::InvalidRuntime)?;
        let work = CompileWork::new(request, installed).map_err(Error::InvalidRequest)?;
        let cache = match CompilationCache::from(std::mem::take(&mut options.cache)) {
            CompilationCache::Disabled => None,
            CompilationCache::Directory(directory) => {
                let digest = runtime
                    .application_digest()
                    .map_err(Error::InvalidRuntime)?;
                Some(ApplicationCacheEntry {
                    directory,
                    key: cache_key(&digest, &work),
                })
            }
        };
        if let Some(artifact) = cache.as_ref().and_then(ApplicationCacheEntry::read) {
            return work
                .publish(artifact)
                .map(Plan::Cached)
                .map_err(Error::Application);
        }
        Self::stage(runtime, work, cache, &options)
            .map(|vm| Plan::Run(Box::new(vm)))
            .map_err(Error::Preparation)
    }

    fn stage(
        runtime: &Runtime,
        work: CompileWork,
        cache: Option<ApplicationCacheEntry>,
        limits: &CompileOptions,
    ) -> Result<Self> {
        let root = bundle::private_tempdir().context("create private compiler root")?;
        let guest = GuestOptions {
            framed: false,
            mode: Mode::Compile,
            max_memory: Some(limits.max_memory),
            max_lifetime: Some(limits.max_lifetime),
            max_fuel: limits.max_fuel,
            ..GuestOptions::new(root.path().join("root"))
        };
        runtime.populate_root(&guest.root, &RootOptions::default())?;
        let workspace = guest.root.join("compile");
        fs::create_dir(&workspace)?;
        bundle::write_files(&workspace, &work.input)?;
        for (app, files) in &work.dependencies.applications {
            bundle::write_files(&workspace.join("lib").join(app), files)?;
        }
        let prepared = runtime.prepare(&guest)?;
        Ok(Self {
            work,
            cache,
            root,
            guest,
            prepared,
        })
    }

    async fn run(&self) -> Result<()> {
        let streams = Streams::new(tokio::io::empty(), tokio::io::empty(), tokio::io::empty());
        match self
            .prepared
            .run(self.guest.clone(), streams, Cancellation::new())
            .await
        {
            ExecutionOutcome::Exited { code: 0 } => Ok(()),
            ExecutionOutcome::Timeout => bail!("compiler VM exceeded its lifetime"),
            ExecutionOutcome::OutOfFuel => bail!("compiler VM ran out of fuel"),
            ExecutionOutcome::Failed { error } => Err(error.context("run compiler VM")),
            other => bail!("compiler VM stopped before completing: {other:?}"),
        }
    }

    fn finish(self) -> Result<CompileOutcome> {
        let workspace = self.root.path().join("root/compile");
        bundle::require_directory(&workspace)?;
        let report: Report = serde_json::from_slice(&bundle::read_regular(
            &workspace.join("report.json"),
            1024 * 1024,
        )?)?;
        if !report.ok {
            return Ok(CompileOutcome::Failed {
                diagnostics: report.diagnostics,
            });
        }
        let artifact = Artifact {
            output: bundle::read_tree(&workspace.join("output"))?,
            diagnostics: report.diagnostics,
        };
        artifact.validate()?;
        if let Some(cache) = &self.cache {
            cache.write(&artifact);
        }
        self.work.publish(artifact)
    }
}
