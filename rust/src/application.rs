mod artifact;
mod bundle;
mod inspect;
mod job;
mod lock;
mod packages;
mod project;
mod reload;

use self::artifact::{Built, CacheSlot};
use self::bundle::{Bundles, Files};
pub use self::inspect::{
    ApplicationResource, Call, CallReport, Instruction, ModuleCalls, StartModule,
    display_module_name,
};
use self::job::{Access, Job, Kind};
pub use self::lock::LockOptions;
pub use self::project::{ProjectOptions, ProjectRequest};
pub use self::reload::{Purge, ReloadFailure, ReloadOptions, ReloadReason, Reloaded};
use crate::engine::runtime_applications::{RuntimeApplications, module_name};
use crate::engine::{ArtifactKind, ArtifactStore};
use crate::{Error, Runtime};
use anyhow::{Context, Result, anyhow, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::{ffi::OsStrExt, fs::PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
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

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct LimitOverrides {
    max_memory: Option<usize>,
    max_lifetime_ms: Option<u64>,
    max_fuel: Option<u64>,
}

impl LimitOverrides {
    fn apply(self, defaults: GuestLimits) -> GuestLimits {
        GuestLimits {
            max_memory: self.max_memory.unwrap_or(defaults.max_memory),
            max_lifetime: self
                .max_lifetime_ms
                .map_or(defaults.max_lifetime, Duration::from_millis),
            max_fuel: self.max_fuel,
        }
    }
}

impl<'de> Deserialize<'de> for GuestLimits {
    fn deserialize<D: serde::Deserializer<'de>>(decoder: D) -> Result<Self, D::Error> {
        LimitOverrides::deserialize(decoder).map(|limits| limits.apply(Self::default()))
    }
}

impl GuestLimits {
    pub(crate) fn project() -> Self {
        Self {
            max_memory: 1024 * 1024 * 1024,
            max_lifetime: Duration::from_secs(300),
            max_fuel: None,
        }
    }

    pub(crate) fn deserialize_project<'de, D: serde::Deserializer<'de>>(
        decoder: D,
    ) -> Result<Self, D::Error> {
        LimitOverrides::deserialize(decoder).map(|limits| limits.apply(Self::project()))
    }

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
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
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

impl ApplicationCache {
    fn applications(&self) -> Result<Option<ArtifactStore>, Error> {
        self.open(ArtifactKind::APPLICATION)
    }

    fn packages(&self) -> Result<Option<ArtifactStore>, Error> {
        self.open(ArtifactKind::PACKAGE)
    }

    fn open(&self, kind: ArtifactKind) -> Result<Option<ArtifactStore>, Error> {
        match self {
            Self::PerUser => Ok(crate::engine::per_user_directory(kind.namespace())
                .and_then(|path| ArtifactStore::open(&path, kind).ok())),
            Self::Disabled => Ok(None),
            Self::Directory(path) => ArtifactStore::open(path, kind)
                .with_context(|| format!("open {} cache at {}", kind.namespace(), path.display()))
                .map(Some)
                .map_err(Error::InvalidOptions),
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

impl std::fmt::Display for CompileDiagnostic {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if let Some(file) = &self.file {
            write!(f, "{file}")?;
            if let Some(line) = self.line {
                write!(f, ":{line}")?;
                if let Some(column) = self.column {
                    write!(f, ":{column}")?;
                }
            }
            f.write_str(": ")?;
        }
        f.write_str(&self.message)
    }
}

impl CompileDiagnostic {
    fn error(file: Option<String>, message: String) -> Self {
        Self {
            severity: DiagnosticSeverity::Error,
            file,
            line: None,
            column: None,
            message,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiagnosticSeverity {
    Warning,
    Error,
}

/// A compiled application bundle and its diagnostics.
#[derive(Debug)]
pub struct Compilation {
    pub bundle: ApplicationBundle,
    pub diagnostics: Vec<CompileDiagnostic>,
    /// One report per application when inspection was requested.
    pub calls: Option<Vec<CallReport>>,
}

/// A private bundle directory ready for [`crate::VmOptions::app_dir`].
/// Keep the handle alive until the VM copies the directory during startup,
/// or [`persist`](Self::persist) it.
#[derive(Debug)]
pub struct ApplicationBundle {
    application: String,
    root: TempDir,
    digest: String,
}

impl ApplicationBundle {
    /// The application the VM starts: the compiled application, the project's, or,
    /// for a composed bundle, a generated one that depends on each bundle's entry.
    pub fn application(&self) -> &str {
        &self.application
    }

    pub fn path(&self) -> &Path {
        self.root.path()
    }

    /// Hex SHA-256 of the bundle's file paths and contents when it was created.
    /// The same inputs compiled by another runtime can produce a different digest.
    pub fn digest(&self) -> &str {
        &self.digest
    }

    /// Reads each application's files, keyed by application and relative path.
    pub fn applications(&self) -> Result<BTreeMap<String, BTreeMap<String, Vec<u8>>>, Error> {
        bundle::BundleImage::read_image(self.path())
            .map(bundle::BundleImage::into_applications)
            .map_err(Error::Application)
    }

    /// Publishes the bundle in a new private directory at `destination`.
    /// Validates the bundle's files before publication. Fails if `destination` exists.
    pub fn persist(self, destination: impl AsRef<Path>) -> Result<(), Error> {
        let destination = destination.as_ref();
        let publish = || {
            let parent = destination
                .parent()
                .filter(|path| !path.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new("."));
            let staged = tempfile::Builder::new()
                .permissions(fs::Permissions::from_mode(0o700))
                .tempdir_in(parent)?;
            let files = bundle::read_tree(self.path())?;
            bundle::write_files(staged.path(), &files)?;
            publish_directory(staged.path(), destination)
                .with_context(|| format!("publish bundle at {}", destination.display()))
        };
        publish().map_err(Error::Application)
    }
}

fn publish_directory(source: &Path, destination: &Path) -> std::io::Result<()> {
    let source = std::ffi::CString::new(source.as_os_str().as_bytes())?;
    let destination = std::ffi::CString::new(destination.as_os_str().as_bytes())?;
    #[cfg(target_os = "linux")]
    let status = unsafe {
        libc::renameat2(
            libc::AT_FDCWD,
            source.as_ptr(),
            libc::AT_FDCWD,
            destination.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    #[cfg(target_os = "macos")]
    let status = unsafe {
        libc::renameatx_np(
            libc::AT_FDCWD,
            source.as_ptr(),
            libc::AT_FDCWD,
            destination.as_ptr(),
            libc::RENAME_EXCL,
        )
    };
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let status = {
        let _ = (source, destination);
        return Err(std::io::ErrorKind::Unsupported.into());
    };
    if status == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

impl Runtime {
    /// Compiles an application in a disposable guest.
    /// A compiler error or a BEAM file rejected by the inspector returns [`Error::Compile`].
    /// Fuel exhaustion and lifetime expiry return [`Error::Execution`].
    pub async fn compile(
        &self,
        request: CompileRequest,
        options: CompileOptions,
    ) -> Result<Compilation, Error> {
        let calls = options.calls;
        self.compile_cached(
            calls,
            &options.limits,
            bundle::Policy::Source,
            move |installed, digest| {
                let (input, work) =
                    CompileWork::plan(request, installed).map_err(Error::InvalidRequest)?;
                let cache = options.cache.applications()?.map(|store| {
                    CacheSlot::new(
                        store,
                        digest,
                        b"kettlecorn-application-8",
                        &[u8::from(calls)],
                        |hash| {
                            input.hash(hash);
                            work.hash(hash);
                        },
                    )
                });
                Ok(((input, work), cache))
            },
            async |(input, work)| {
                let dependencies = work.dependencies.clone();
                let compiled = Job::execute(
                    self,
                    Kind::COMPILE,
                    &options.limits,
                    Access::default(),
                    move |workspace| {
                        bundle::write_files(&workspace.join("src"), &input.sources)?;
                        for (app, files) in &dependencies.applications {
                            bundle::write_files(&workspace.join("lib").join(app), files)?;
                        }
                        Ok(input.request)
                    },
                    |workspace, report: Report| {
                        let compiled = Report::compiled(workspace, report)?;
                        compiled.validate().map_err(Error::Application)?;
                        Ok(compiled)
                    },
                )
                .await?;
                work.build(compiled)
            },
        )
        .await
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
        let files = blocking(move || {
            let installed = runtime.runtime_applications()?;
            let bundles = Bundles::load(&[bundle], installed).map_err(Error::InvalidRequest)?;
            Ok::<_, Error>(bundles.inspection_files())
        })
        .await??;
        let inspection = inspect::inspect(self, files, &limits).await?;
        if !inspection.refused.is_empty() {
            return Err(Error::compile(
                inspection.refused.into_iter().map(refused).collect(),
            ));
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
        blocking(move || compose(&runtime, &directories)).await?
    }
}

fn compose(runtime: &Runtime, directories: &[PathBuf]) -> Result<ApplicationBundle, Error> {
    let installed = runtime.runtime_applications()?;
    Bundles::load(directories, installed)
        .and_then(|bundles| bundles.compose(installed))
        .map_err(Error::InvalidRequest)?
        .materialize(&installed.compatibility)
        .map_err(Error::Application)
}

struct CompileWork {
    application: ApplicationSpec,
    dependencies: Arc<Bundles>,
}

impl CompileWork {
    fn plan(
        request: CompileRequest,
        installed: &RuntimeApplications,
    ) -> Result<(CompileInput, Self)> {
        let CompileRequest {
            application,
            sources,
            dependencies,
        } = request;
        application.validate()?;
        let input = compiler_inputs(sources)?;
        let dependencies = Bundles::load(&dependencies, installed)?;
        ensure!(
            !dependencies.applications.contains_key(&application.name)
                && !installed.has_application(&application.name),
            "application {} already exists in the dependencies or the runtime",
            application.name
        );
        Ok((
            input,
            Self {
                application,
                dependencies: Arc::new(dependencies),
            },
        ))
    }

    fn build(self, compiled: Compiled) -> Result<Built, Error> {
        let modules = compiled.output.keys().filter_map(|name| module_name(name));
        let resource = bundle::app_resource(&self.application, modules);
        let name = self.application.name;
        let files = compiled
            .output
            .into_iter()
            .chain([(format!("{name}.app"), resource)])
            .map(|(file, bytes)| (format!("ebin/{file}"), bytes))
            .collect();
        Ok(Built {
            image: Arc::unwrap_or_clone(self.dependencies)
                .with_entry(name, files)
                .map_err(Error::Application)?,
            diagnostics: compiled.diagnostics,
        })
    }

    fn hash(&self, digest: &mut Sha256) {
        let ApplicationSpec {
            name,
            version,
            applications,
            start_module,
        } = &self.application;
        bundle::hash_bytes(digest, name.as_bytes());
        bundle::hash_bytes(digest, version.as_bytes());
        digest.update((applications.len() as u64).to_be_bytes());
        for application in applications {
            bundle::hash_bytes(digest, application.as_bytes());
        }
        digest.update([u8::from(start_module.is_some())]);
        bundle::hash_bytes(digest, start_module.as_deref().unwrap_or("").as_bytes());
        self.dependencies.hash(digest);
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

struct CompileInput {
    sources: Files,
    request: Vec<u8>,
}

impl CompileInput {
    fn hash(&self, digest: &mut Sha256) {
        bundle::hash_files(digest, &self.sources);
        bundle::hash_bytes(digest, &self.request);
    }
}

fn compiler_inputs(sources: Files) -> Result<CompileInput> {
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
    Ok(CompileInput {
        sources,
        request: manifest,
    })
}

#[derive(Deserialize)]
struct Report {
    ok: bool,
    diagnostics: Vec<CompileDiagnostic>,
}

impl Report {
    fn compiled(workspace: &Path, report: Self) -> Result<Compiled, Error> {
        if !report.ok {
            return Err(Error::compile(report.diagnostics));
        }
        Ok(Compiled {
            output: bundle::read_tree(&workspace.join("output")).map_err(Error::Application)?,
            diagnostics: report.diagnostics,
        })
    }
}

/// The compiler guest's modules, by `.beam` file name, and its diagnostics.
struct Compiled {
    output: Files,
    diagnostics: Vec<CompileDiagnostic>,
}

impl Compiled {
    /// The launcher writes the `.app` file. Accepting one from the compiler guest
    /// would let compile-time code override `mod`, `applications`, or `env`.
    fn validate(&self) -> Result<()> {
        for name in self.output.keys() {
            ensure!(
                bundle::relative_path(name)
                    && module_name(name)
                        .is_some_and(|module| (1..=255).contains(&module.chars().count())),
                "unexpected compiler output {name:?}"
            );
        }
        Ok(())
    }
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, Error> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|error| Error::Application(error.into()))
}

fn refused(refused: inspect::Refused) -> CompileDiagnostic {
    CompileDiagnostic::error(Some(refused.file), refused.message)
}
