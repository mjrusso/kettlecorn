mod cache;
#[cfg(feature = "cli")]
pub(crate) use cache::digest_hex;
#[cfg(test)]
mod embedding_tests;
mod epoch;
mod installed;
mod network;
#[cfg(feature = "http")]
mod outgoing;
mod root;
mod runtime;
pub(crate) mod runtime_applications;
pub(crate) mod snapshot;
pub(crate) mod streams;
mod usage;

pub use store::CacheLocation;
pub(crate) use store::{ArtifactKind, ArtifactStore};
mod store;

pub use network::{NetworkAccess, NetworkRule, NetworkRules};
pub(crate) use root::RootOptions;
pub use root::WritableDirs;
pub(crate) use runtime::GuestOptions;
pub(crate) use runtime::Mode;
pub use runtime::{Filesystem, Preload, Runtime};
pub(crate) use tokio_util::sync::CancellationToken as Cancellation;
pub(crate) use usage::Usage;

use anyhow::{Context, Result};
use epoch::EpochClock;
use sha2::Digest;
use snapshot::gate::FramePosition;
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;
use usage::{Limits, Metered};
use wasmtime::component::{Component, Linker, ResourceTable, WasmList};
use wasmtime::{CallHook, Config, Engine, Store, StoreLimitsBuilder, Trap, UpdateDeadline};
use wasmtime_wasi::p3::bindings::Command;
use wasmtime_wasi::{I32Exit, WasiCtx, WasiCtxView, WasiView};

pub(crate) const WASMTIME_VERSION: &str = env!("KETTLECORN_WASMTIME_VERSION");

#[derive(Debug, serde::Serialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub(crate) enum ExecutionOutcome {
    Exited {
        code: i32,
    },
    Cancelled,
    Timeout,
    OutOfFuel,
    Failed {
        #[serde(skip)]
        error: anyhow::Error,
    },
}

struct EngineState {
    engine: Engine,
    clock: EpochClock,
}

pub(crate) struct PreparedComponent {
    engine: Arc<EngineState>,
    component: Component,
}

/// The BEAM component file that was compiled, and its SHA-256 digest.
/// Checkpoint preparation rewrites a copy of these bytes, and the digest is
/// part of an archive's compatibility identity.
pub(crate) struct ComponentSource {
    pub(crate) bytes: Vec<u8>,
    pub(crate) digest: [u8; 32],
}

#[derive(Default)]
pub(crate) struct Preparation {
    engines: [Option<Arc<EngineState>>; 2],
    variants: [ComponentVariant; 2],
}

#[derive(Default)]
struct ComponentVariant {
    components: [Option<Arc<PreparedComponent>>; 2],
    digest: Option<[u8; 32]>,
    source: Option<Arc<ComponentSource>>,
}

impl ComponentVariant {
    fn record_digest(&mut self, digest: [u8; 32]) -> Result<()> {
        let recorded = self.digest.get_or_insert(digest);
        anyhow::ensure!(
            *recorded == digest,
            "the BEAM component changed after it was compiled"
        );
        Ok(())
    }
}

impl Preparation {
    fn source(&mut self, runtime: &Runtime, http: bool) -> Result<Arc<ComponentSource>> {
        let variant = &mut self.variants[usize::from(http)];
        if let Some(source) = &variant.source {
            return Ok(source.clone());
        }
        let bytes = std::fs::read(runtime.component(http)).context("read BEAM component")?;
        let digest = sha2::Sha256::digest(&bytes).into();
        variant.record_digest(digest)?;
        let source = Arc::new(ComponentSource { bytes, digest });
        variant.source = Some(source.clone());
        Ok(source)
    }
}

#[derive(Clone)]
pub(crate) struct PreparedRuntime {
    runtime: Runtime,
    compiled: Arc<PreparedComponent>,
    options: GuestOptions,
}

struct State {
    ctx: WasiCtx,
    table: ResourceTable,
    limits: Limits,
    /// With a sockets allowlist, the rules and the addresses allowed names resolved to.
    sockets: Option<Arc<network::SocketPolicy>>,
    #[cfg(feature = "http")]
    http: wasmtime_wasi_http::WasiHttpCtx,
    /// The HTTP grant's sender, with its allowlist and proxy.
    #[cfg(feature = "http")]
    http_hooks: outgoing::HttpHooks,
}

impl WasiView for State {
    fn ctx(&mut self) -> WasiCtxView<'_> {
        WasiCtxView {
            ctx: &mut self.ctx,
            table: &mut self.table,
        }
    }
}

#[cfg(feature = "http")]
impl wasmtime_wasi_http::WasiHttpView for State {
    fn http(&mut self) -> wasmtime_wasi_http::WasiHttpCtxView<'_> {
        wasmtime_wasi_http::WasiHttpCtxView {
            ctx: &mut self.http,
            table: &mut self.table,
            hooks: &mut self.http_hooks,
        }
    }
}

fn engine(fuel: bool) -> Result<Engine> {
    Ok(Engine::new(&engine_config(fuel))?)
}

fn engine_config(fuel: bool) -> Config {
    let mut config = Config::new();
    config
        .wasm_component_model_async(true)
        .wasm_component_model_threading(true)
        .cranelift_opt_level(wasmtime::OptLevel::Speed)
        .parallel_compilation(true)
        .epoch_interruption(true)
        .consume_fuel(fuel);
    config
}

impl Runtime {
    pub(crate) fn prepare(&self, options: GuestOptions) -> Result<PreparedRuntime, crate::Error> {
        self.stage_guest_root(&options)
            .map_err(crate::Error::InvalidOptions)?;
        let compiled = self.prepare_variant(
            options.http.granted(),
            options.max_fuel.is_some(),
            &options.cache,
            Some(&options.root),
        )?;
        Ok(PreparedRuntime {
            runtime: self.clone(),
            compiled,
            options,
        })
    }

    /// Returns the bytes and digest of the BEAM component for the `http`
    /// variant. The first call reads the file and keeps it.
    pub(crate) fn component_source(&self, http: bool) -> Result<Arc<ComponentSource>> {
        #[cfg(not(feature = "http"))]
        anyhow::ensure!(!http, "this launcher was built without HTTP support");
        self.preparation
            .lock()
            .map_err(|_| anyhow::anyhow!("runtime preparation panicked"))?
            .source(self, http)
    }

    pub(crate) fn stage_guest_root(&self, options: &GuestOptions) -> Result<()> {
        self.validate(options)?;
        if let Filesystem::ReadOnly { writable_dirs } = &options.filesystem {
            writable_dirs.stage(&options.root)?;
        }
        Ok(())
    }

    pub(crate) fn prepare_variant(
        &self,
        http: bool,
        fuel: bool,
        cache: &CacheLocation,
        guest_root: Option<&Path>,
    ) -> Result<Arc<PreparedComponent>, crate::Error> {
        #[cfg(not(feature = "http"))]
        if http {
            return Err(crate::Error::Preparation(anyhow::anyhow!(
                "this launcher was built without HTTP support"
            )));
        }
        let index = usize::from(fuel);
        let variant_index = usize::from(http);
        let mut preparation = self.preparation.lock().map_err(|_| {
            crate::Error::Preparation(anyhow::anyhow!("runtime preparation panicked"))
        })?;
        if preparation.variants[variant_index].components[index].is_none() {
            if preparation.engines[index].is_none() {
                let engine = engine(fuel).map_err(crate::Error::Preparation)?;
                let clock = EpochClock::start(engine.clone());
                preparation.engines[index] = Some(Arc::new(EngineState { engine, clock }));
            }
            let engine = preparation.engines[index].as_ref().unwrap().clone();
            let (component, digest) =
                cache.compile(&engine.engine, &self.component(http), guest_root)?;
            preparation.variants[variant_index]
                .record_digest(digest)
                .map_err(crate::Error::Preparation)?;
            preparation.variants[variant_index].components[index] =
                Some(Arc::new(PreparedComponent { engine, component }));
        }
        Ok(preparation.variants[variant_index].components[index]
            .as_ref()
            .unwrap()
            .clone())
    }
}

#[cfg(test)]
type WallClockSetup = dyn Fn(&mut wasmtime_wasi::WasiCtxBuilder) + Send + Sync;

pub(crate) struct Start {
    prepared: PreparedRuntime,
    mode: StartMode,
    clock: snapshot::Clock,
    owned_root: Option<tempfile::TempDir>,
    lifetime_deadline: Option<Instant>,
    #[cfg(test)]
    wall_clock: Option<Box<WallClockSetup>>,
}

pub(crate) struct CheckpointCapture {
    pub(crate) live: snapshot::live::LiveCapture,
    pub(crate) inputs: Arc<snapshot::live::Inputs>,
}

enum StartMode {
    Boot,
    Restore {
        point: snapshot::ResumePoint,
        generation: snapshot::RestoreGeneration,
    },
}

impl PreparedRuntime {
    pub(crate) fn options(&self) -> &GuestOptions {
        &self.options
    }

    pub(crate) fn supports_live_checkpoint(&self) -> bool {
        self.compiled
            .component
            .component_type()
            .get_import(&self.compiled.engine.engine, "snapshot-live-preflight")
            .is_some()
    }

    pub(crate) fn boot(self) -> Start {
        self.start(StartMode::Boot)
    }

    fn restore(
        self,
        point: snapshot::ResumePoint,
        generation: snapshot::RestoreGeneration,
    ) -> Start {
        self.start(StartMode::Restore { point, generation })
    }

    fn start(self, mode: StartMode) -> Start {
        let clock = snapshot::Clock::new(mode.monotonic_offset());
        Start {
            prepared: self,
            mode,
            clock,
            owned_root: None,
            lifetime_deadline: None,
            #[cfg(test)]
            wall_clock: None,
        }
    }

    pub(crate) async fn run(
        self,
        streams: streams::Streams,
        cancel: Cancellation,
    ) -> ExecutionOutcome {
        self.boot().run(streams, cancel).await
    }
}

impl StartMode {
    fn monotonic_offset(&self) -> u64 {
        match self {
            Self::Boot => 0,
            Self::Restore { point, .. } => point.monotonic_ns,
        }
    }
}

impl Start {
    pub(crate) fn options(&self) -> &GuestOptions {
        self.prepared.options()
    }

    pub(crate) fn checkpointable(
        self,
        inputs: Arc<snapshot::live::Inputs>,
    ) -> (Self, CheckpointCapture) {
        let live =
            snapshot::live::LiveCapture::new(self.options().root.clone(), self.clock.clone());
        (self, CheckpointCapture { live, inputs })
    }

    #[cfg(feature = "cli")]
    pub(crate) fn with_lifetime_deadline(mut self, deadline: Option<Instant>) -> Self {
        self.lifetime_deadline = deadline;
        self
    }

    #[cfg(test)]
    fn with_wall_clock(
        mut self,
        clock: impl wasmtime_wasi::HostWallClock + Clone + Sync + 'static,
    ) -> Self {
        self.wall_clock = Some(Box::new(move |builder| {
            builder.wall_clock(clock.clone());
        }));
        self
    }

    pub(crate) fn with_owned_root(mut self, root: tempfile::TempDir) -> Self {
        self.owned_root = Some(root);
        self
    }

    pub(crate) fn into_owned_root(self) -> Option<tempfile::TempDir> {
        self.owned_root
    }

    pub(crate) fn last_request(&self) -> u32 {
        match &self.mode {
            StartMode::Boot => 0,
            StartMode::Restore { point, .. } => point.last_request.get(),
        }
    }

    pub(crate) async fn run(
        self,
        streams: streams::Streams,
        cancel: Cancellation,
    ) -> ExecutionOutcome {
        self.execute(streams, cancel, None)
            .await
            .unwrap_or_else(|error| ExecutionOutcome::Failed { error })
    }

    pub(crate) async fn execute(
        &self,
        streams: streams::Streams,
        cancel: Cancellation,
        capture: Option<snapshot::live::LiveCapture>,
    ) -> Result<ExecutionOutcome> {
        if cancel.is_cancelled() {
            return Ok(ExecutionOutcome::Cancelled);
        }
        let options = self.options();
        let deadline = match self.lifetime_deadline {
            Some(deadline) => Some(deadline),
            None => lifetime_deadline(options.max_lifetime)?,
        };
        let engine = &self.prepared.compiled.engine.engine;
        let component = &self.prepared.compiled.component;
        let checkpointable = capture.is_some();
        let capture = capture.map(Arc::new);
        let live_preflight = capture.as_ref().map(|capture| capture.gate.clone());
        let metered = options.max_fuel.is_some();
        let mut linker = Linker::<State>::new(engine);
        wasmtime_wasi::p3::add_to_linker(&mut linker)?;
        linker
            .root()
            .func_wrap("snapshot-enabled", move |_, (): ()| Ok((checkpointable,)))?;
        linker.root().func_wrap_async(
            "snapshot-live-preflight",
            move |_, (to_guest, from_guest, attempt): (u64, u64, u32)| {
                let live_preflight = live_preflight.clone();
                Box::new(async move {
                    let Some(gate) = live_preflight else {
                        return Ok((false,));
                    };
                    let Some(attempt) = std::num::NonZeroU32::new(attempt) else {
                        return Ok((false,));
                    };
                    Ok((gate
                        .preflight(
                            FramePosition {
                                to_guest,
                                from_guest,
                            },
                            attempt,
                        )
                        .await,))
                })
            },
        )?;
        linker.root().func_wrap_async(
            "snapshot-point",
            move |store, (image, to_guest, from_guest): (WasmList<u8>, u64, u64)| {
                let capture_point = capture.clone();
                Box::new(async move {
                    let empty = store.data().table.is_empty();
                    let position = FramePosition {
                        to_guest,
                        from_guest,
                    };
                    let fuel = metered.then(|| store.get_fuel()).transpose()?;
                    let accepted = if let Some(capture) = capture_point {
                        let bytes = if empty {
                            Ok(image.as_le_slice(&store))
                        } else {
                            Err(snapshot::live::OpenResources)
                        };
                        capture.capture(bytes, position, fuel, deadline).await
                    } else {
                        false
                    };
                    let result = if accepted { Ok(()) } else { Err(()) };
                    Ok((result,))
                })
            },
        )?;
        let sockets = match &options.network {
            NetworkAccess::Only(rules) => {
                // Replace Wasmtime's name lookup with one limited to allowed names.
                linker.allow_shadowing(true);
                wasmtime_wasi::p3::bindings::sockets::ip_name_lookup::add_to_linker::<
                    State,
                    network::Lookup,
                >(&mut linker, |state| {
                    network::LookupView(state.sockets.as_ref())
                })?;
                linker.allow_shadowing(false);
                Some(network::SocketPolicy::new(rules.clone()))
            }
            _ => None,
        };
        #[cfg(feature = "http")]
        if options.http.granted() {
            wasmtime_wasi_http::p3::add_to_linker(&mut linker)?;
        }

        let guest = self.prepared.runtime.guest_settings(options);
        let mut builder = WasiCtx::builder();
        builder
            .stdin(streams.stdin)
            .stdout(streams.stdout)
            .stderr(streams.stderr)
            .envs(&guest.environment)
            .args(&guest.arguments)
            .allow_blocking_current_thread(options.blocking_filesystem);
        builder.monotonic_clock(self.clock.clone());
        #[cfg(test)]
        if let Some(configure) = &self.wall_clock {
            configure(&mut builder);
        }
        for (host, guest, permissions) in options.filesystem.preopens(&options.root) {
            builder.preopened_dir(host, guest, permissions)?;
        }
        if options.network.granted() {
            builder
                .allow_tcp(true)
                .allow_udp(true)
                .allow_ip_name_lookup(true);
        }
        match &sockets {
            Some(policy) => {
                let policy = policy.clone();
                builder.socket_addr_check(move |addr, use_| {
                    let allowed = policy.allows(addr, use_);
                    Box::pin(async move { allowed })
                });
            }
            None if options.network.granted() => {
                builder.inherit_network();
            }
            None => {}
        }
        #[cfg(feature = "http")]
        let http_hooks = outgoing::HttpHooks {
            rules: options.http.rules().cloned(),
            proxies: if options.http.granted() {
                outgoing::Proxies::from_env()?
            } else {
                None
            },
            ..outgoing::HttpHooks::default()
        };
        let mut limits = StoreLimitsBuilder::new();
        if let Some(bytes) = options.max_memory {
            limits = limits.memory_size(bytes);
        }
        let store = Store::new(
            engine,
            State {
                ctx: builder.build(),
                table: ResourceTable::new(),
                limits: Limits::new(limits.build(), options.usage.clone()),
                sockets,
                #[cfg(feature = "http")]
                http: wasmtime_wasi_http::WasiHttpCtx::new(),
                #[cfg(feature = "http")]
                http_hooks,
            },
        );
        let mut store = Metered::new(store, options.usage.clone(), options.max_fuel);
        store.limiter(|state| &mut state.limits);
        let budget = options.max_fuel;
        if let Some(budget) = budget {
            store.set_fuel(budget)?;
        }
        // Usage changes only while WebAssembly runs. Sampling it on calls into
        // the host and on epoch ticks keeps it within one tick.
        let usage = options.usage.clone();
        store.call_hook(move |store, transition| {
            if matches!(transition, CallHook::CallingHost) {
                usage.sample(budget, store);
            }
            Ok(())
        });
        let stopped = cancel.clone();
        let usage = options.usage.clone();
        store.epoch_deadline_callback(move |store| {
            usage.sample(budget, store);
            if stopped.is_cancelled() || deadline.is_some_and(|end| Instant::now() >= end) {
                return Err(Trap::Interrupt.into());
            }
            Ok(UpdateDeadline::Yield(1))
        });
        store.set_epoch_deadline(1);
        let usage = options.usage.clone();
        let execution = self.prepared.compiled.engine.clock.drive(async {
            if let StartMode::Restore { generation, .. } = &self.mode {
                let instance = linker.instantiate_async(&mut *store, component).await?;
                let resume = instance.get_typed_func::<(u32, bool), ()>(&mut *store, "resume")?;
                usage.instantiated();
                store
                    .run_concurrent(async move |store| {
                        resume
                            .call_concurrent(store, (generation.ordinal(), checkpointable))
                            .await
                    })
                    .await??;
                return Ok(ExecutionOutcome::Exited { code: 0 });
            }
            let command = Command::instantiate_async(&mut *store, component, &linker).await?;
            usage.instantiated();
            let result = store
                .run_concurrent(async move |store| command.wasi_cli_run().call_run(store).await)
                .await??;
            Ok::<_, anyhow::Error>(ExecutionOutcome::Exited {
                code: if result.is_ok() { 0 } else { 1 },
            })
        });
        let result = tokio::select! {
            biased;
            _ = cancel.cancelled() => Ok(ExecutionOutcome::Cancelled),
            _ = expiration(deadline.map(Into::into)) => Ok(ExecutionOutcome::Timeout),
            result = execution => result,
        };
        match result {
            Err(_) if cancel.is_cancelled() => Ok(ExecutionOutcome::Cancelled),
            Err(error) => match error.downcast_ref::<Trap>() {
                Some(Trap::OutOfFuel) => Ok(ExecutionOutcome::OutOfFuel),
                Some(Trap::Interrupt) if deadline.is_some_and(|end| Instant::now() >= end) => {
                    Ok(ExecutionOutcome::Timeout)
                }
                _ => error
                    .downcast::<I32Exit>()
                    .map(|exit| ExecutionOutcome::Exited { code: exit.0 }),
            },
            other => other,
        }
    }
}

pub(crate) fn lifetime_deadline(lifetime: Option<std::time::Duration>) -> Result<Option<Instant>> {
    lifetime
        .map(|duration| {
            Instant::now()
                .checked_add(duration)
                .ok_or_else(|| anyhow::anyhow!("guest lifetime is too large"))
        })
        .transpose()
}

pub(crate) async fn expiration(deadline: Option<tokio::time::Instant>) {
    match deadline {
        Some(end) => tokio::time::sleep_until(end).await,
        None => std::future::pending::<()>().await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn fixture() -> (tempfile::TempDir, Runtime, GuestOptions) {
        let base = tempfile::tempdir().unwrap();
        let directory = base.path().join("runtime");
        let launch = directory.join("launch");
        fs::create_dir_all(&launch).unwrap();
        fs::write(
            directory.join("manifest.json"),
            serde_json::json!({
                "protocol": crate::protocol::VERSION,
                "otp": "29",
                "elixir": "1.20.5",
                "tested_with": {"wasmtime": WASMTIME_VERSION},
            })
            .to_string(),
        )
        .unwrap();
        for name in ["env", "emulator-args", "init-args", "libraries"] {
            fs::write(launch.join(name), "").unwrap();
        }
        for (name, module) in [("module", "beam.wasm"), ("http-module", "beam-http.wasm")] {
            fs::write(launch.join(name), module).unwrap();
            fs::write(directory.join(module), b"\0asm\x0d\0\x01\0").unwrap();
        }
        fs::write(launch.join("application-digest"), "0".repeat(64)).unwrap();
        let root = base.path().join("root");
        fs::create_dir(&root).unwrap();
        let mut options = GuestOptions::new(root);
        options.cache = CacheLocation::Directory(base.path().join("cache"));
        (base, Runtime::load(directory).unwrap(), options)
    }

    #[test]
    fn explicit_load_ignores_release_metadata() -> anyhow::Result<()> {
        let (base, _, _) = fixture();
        let runtime = base.path().join("runtime");
        let path = runtime.join("manifest.json");
        let mut manifest: serde_json::Value = serde_json::from_slice(&fs::read(&path)?)?;
        manifest["kettlecorn"] = serde_json::json!(false);
        manifest["platform"] = serde_json::json!({ "custom": true });
        fs::write(path, serde_json::to_vec(&manifest)?)?;
        Runtime::load(runtime)?;
        Ok(())
    }

    #[test]
    fn load_rejects_an_incompatible_protocol() {
        let directory = tempfile::tempdir().unwrap();
        let manifest = serde_json::json!({
            "protocol": 0,
            "otp": "29",
            "elixir": "1.20.5",
            "tested_with": {"wasmtime": WASMTIME_VERSION},
        });
        fs::write(directory.path().join("manifest.json"), manifest.to_string()).unwrap();
        let error = Runtime::load(directory.path()).err().unwrap();
        assert!(format!("{error:#}").contains("runtime protocol"));
    }

    #[test]
    fn runtime_retries_loading_its_installed_applications() {
        use crate::Error;

        let (base, runtime, _) = fixture();
        let modules = base.path().join("runtime/root/lib/kernel/ebin");
        let Err(Error::InvalidRuntime(error)) = runtime.runtime_applications() else {
            panic!("expected the missing library directory to fail");
        };
        assert!(error.downcast_ref::<std::io::Error>().is_some());
        fs::create_dir_all(&modules).unwrap();
        fs::write(modules.join("kernel.beam"), b"").unwrap();

        let cloned = runtime.clone();
        assert_eq!(
            cloned
                .runtime_applications()
                .unwrap()
                .module_owner("kernel"),
            Some("kernel")
        );
        assert!(std::ptr::eq(
            runtime.runtime_applications().unwrap(),
            cloned.runtime_applications().unwrap()
        ));
    }

    #[tokio::test]
    async fn start_rejects_a_nonempty_writable_directory_as_invalid_options() {
        let (base, runtime, _) = fixture();
        let dir = base.path().join("runtime/root/home");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("file"), "").unwrap();
        let mut options = crate::VmOptions::default();
        options.filesystem = Filesystem::ReadOnly {
            writable_dirs: WritableDirs::new(["/home".into()]).unwrap(),
        };
        assert!(matches!(
            runtime.start(options).await,
            Err(crate::Error::InvalidOptions(error))
                if format!("{error:#}").contains("directory must be empty after staging")
        ));
    }

    #[tokio::test]
    async fn start_rejects_a_zero_frame_write_timeout() {
        let (_base, runtime, _) = fixture();
        let mut options = crate::VmOptions::default();
        options.frame_write_timeout = std::time::Duration::ZERO;
        assert!(matches!(
            runtime.start(options).await,
            Err(crate::Error::InvalidOptions(error))
                if error.to_string().contains("frame_write_timeout")
        ));
    }

    #[test]
    fn already_cancelled_execution_does_not_compile() {
        let (base, runtime, options) = fixture();
        let prepared = runtime.prepare(options).unwrap();
        fs::remove_dir_all(base.path().join("cache")).unwrap();
        let cancel = Cancellation::default();
        cancel.cancel();
        let executor = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        for _ in 0..64 {
            let (streams, _peer) =
                streams::Streams::memory(std::num::NonZeroUsize::new(64).unwrap());
            assert!(matches!(
                executor.block_on(prepared.clone().run(streams, cancel.clone())),
                ExecutionOutcome::Cancelled
            ));
        }
        drop(executor);
        assert!(!base.path().join("cache").exists());
    }

    #[test]
    fn a_source_read_after_compiling_must_match_the_compiled_digest() {
        let (_base, runtime, options) = fixture();
        runtime.prepare(options).unwrap();
        let path = runtime.component(false);
        let mut changed = fs::read(&path).unwrap();
        changed.push(0);
        fs::write(&path, changed).unwrap();
        assert!(runtime.component_source(false).is_err());
    }

    #[tokio::test]
    async fn concurrent_warmups_prepare_variants_without_a_guest_root() {
        let (base, runtime, options) = fixture();
        fs::remove_dir(&options.root).unwrap();
        let mut variants = Vec::new();
        for http in [false, true] {
            if http && !cfg!(feature = "http") {
                continue;
            }
            for fuel in [false, true] {
                let mut variant = options.clone();
                let access = if http {
                    NetworkAccess::Any
                } else {
                    NetworkAccess::Denied
                };
                variant.http = access;
                variant.max_fuel = fuel.then_some(1);
                variants.push(variant);
            }
        }
        let mut warmups = tokio::task::JoinSet::new();
        for variant in &variants {
            for _ in 0..4 {
                let runtime = runtime.clone();
                let mut options = crate::VmOptions::default();
                options.http = if variant.http.granted() {
                    NetworkAccess::Any
                } else {
                    NetworkAccess::Denied
                };
                options.max_fuel = variant.max_fuel;
                warmups.spawn(async move { runtime.warm_up(&options).await });
            }
        }
        while let Some(result) = warmups.join_next().await {
            result.unwrap().unwrap();
        }
        assert!(!options.root.exists());
        fs::create_dir(&options.root).unwrap();
        for module in ["beam.wasm", "beam-http.wasm"] {
            fs::remove_file(base.path().join("runtime").join(module)).unwrap();
        }
        for variant in variants {
            assert!(runtime.clone().prepare(variant).is_ok());
        }
        assert!(!base.path().join("cache").exists());
    }
}
