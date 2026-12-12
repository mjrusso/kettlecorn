use super::{
    CheckpointCapture, ComponentSource, EngineState, GuestOptions, PreparedComponent,
    PreparedRuntime, Runtime, Start, engine_config,
};
use anyhow::{Context, Result, ensure};
use futures_util::FutureExt;
use sha2::{Digest, Sha256};
use std::fs;
use std::sync::{Arc, Mutex};
use wasmparser::{Operator, Parser, Payload};
use wasmtime::Engine;
use wasmtime_wasi::{HostMonotonicClock, clocks::MonotonicClock};
use wasmtime_wizer::{ComponentInstanceState, Wizer};

const PAGE_BYTES: usize = 65_536;
// Must equal MAX_SNAPSHOT_PAGES × 64 KiB in c/src/parking.c.
pub(crate) const MAX_IMAGE_BYTES: usize = 128 * 1024 * 1024;
// Must equal KETTLECORN_RESTORE_GENERATIONS in c/include/kettlecorn_platform.h.
pub(crate) const GENERATIONS: u32 = 1 << 22;

#[derive(Clone, Copy)]
pub(crate) struct RestoreGeneration(u32);

impl RestoreGeneration {
    pub(crate) fn new(ordinal: u32) -> Result<Self> {
        ensure!(
            ordinal < GENERATIONS,
            "restore generation must be below {GENERATIONS}"
        );
        Ok(Self(ordinal))
    }

    pub(crate) fn ordinal(self) -> u32 {
        self.0
    }
}

pub(crate) mod gate;
pub(crate) mod live;
pub(crate) mod portable;
pub(crate) mod root;

pub(crate) async fn blocking<T: Send + 'static>(
    label: &'static str,
    work: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    tokio::task::spawn_blocking(work).await.context(label)?
}

pub(crate) fn prepare_checkpoint_source(
    runtime: Runtime,
    mut options: GuestOptions,
) -> Result<(Start, CheckpointCapture), crate::Error> {
    options.checkpoint_transport();
    let http = options.http.granted();
    let prepared = runtime.prepare(options)?;
    if !prepared.supports_live_checkpoint() {
        return Err(crate::Error::InvalidRuntime(anyhow::anyhow!(
            "runtime does not support live checkpoints"
        )));
    }
    let source = runtime
        .component_source(http)
        .map_err(crate::Error::Preparation)?;
    let identity = portable::identity(&runtime, prepared.options(), &source)
        .map_err(crate::Error::Checkpoint)?;
    let inputs = live::Inputs::new(identity, prepared.options().clone(), source)
        .map_err(crate::Error::Checkpoint)?;
    Ok(prepared.boot().checkpointable(Arc::new(inputs)))
}

#[derive(Clone)]
pub(crate) struct Checkpoint<Root = Arc<tempfile::TempDir>> {
    cut: Arc<live::Cut>,
    pub(crate) root: Root,
    last_request: std::num::NonZeroU32,
}

#[derive(Clone, Copy)]
pub(crate) struct ResumePoint {
    pub(super) monotonic_ns: u64,
    pub(super) last_request: std::num::NonZeroU32,
}

#[derive(Clone)]
pub(crate) struct PreparedImage {
    prepared: PreparedRuntime,
    point: ResumePoint,
    inputs: Arc<live::Inputs>,
}

impl PreparedImage {
    pub(crate) fn start(
        mut self,
        root: tempfile::TempDir,
        generation: RestoreGeneration,
    ) -> (Start, Arc<live::Inputs>) {
        self.prepared.options.root = root.path().join("root");
        let start = self
            .prepared
            .restore(self.point, generation)
            .with_owned_root(root);
        (start, self.inputs)
    }

    pub(crate) fn start_copy(
        mut self,
        template: &tempfile::TempDir,
        generation: RestoreGeneration,
    ) -> Result<(Start, CheckpointCapture)> {
        let root = tempfile::tempdir().context("create restored VM directory")?;
        root::copy(&template.path().join("root"), &root.path().join("root"))?;
        self.prepared.options.usage = Arc::default();
        let (start, inputs) = self.start(root, generation);
        Ok(start.checkpointable(inputs))
    }
}

fn prepare_checkpoint_image(
    runtime: Runtime,
    mut options: GuestOptions,
    cache: &fs::File,
    cut: &live::Cut,
    source: &ComponentSource,
) -> Result<PreparedRuntime> {
    let fuel = cut.fuel.is_some();
    let digest = mapped_digest(
        &Sha256::new()
            .chain_update(source.digest)
            .chain_update(&cut.image.bytes)
            .finalize()
            .into(),
    );
    let engine = image_engine(fuel)?;
    let component =
        super::cache::prepare_mapped(&engine, &digest, cache, || cut.image.rewrite(&source.bytes))?;
    options.max_fuel = cut.fuel;
    options.max_lifetime = cut.lifetime;
    let clock = super::EpochClock::start(engine.clone());
    Ok(PreparedRuntime {
        runtime,
        options,
        compiled: Arc::new(PreparedComponent {
            engine: Arc::new(EngineState { engine, clock }),
            component,
        }),
    })
}

#[derive(Clone)]
pub(crate) struct Clock {
    source: Arc<ClockSource>,
    offset: u64,
}

struct ClockSource {
    clock: MonotonicClock,
    time: Mutex<PauseTime>,
}

#[derive(Default)]
struct PauseTime {
    since: Option<u64>,
    total: u64,
}

pub(super) struct PauseClock<'a> {
    source: &'a ClockSource,
}

impl Clock {
    pub(crate) fn new(offset: u64) -> Self {
        Self {
            source: Arc::new(ClockSource {
                clock: MonotonicClock::new(),
                time: Mutex::default(),
            }),
            offset,
        }
    }

    pub(super) fn pause(&self) -> PauseClock<'_> {
        self.source.time.lock().unwrap().since = Some(self.source.clock.now());
        PauseClock {
            source: &self.source,
        }
    }
}

impl Drop for PauseClock<'_> {
    fn drop(&mut self) {
        let mut time = self.source.time.lock().unwrap();
        let started = time.since.take().expect("clock is paused");
        time.total += self.source.clock.now().saturating_sub(started);
    }
}

impl HostMonotonicClock for Clock {
    fn resolution(&self) -> u64 {
        self.source.clock.resolution()
    }

    fn now(&self) -> u64 {
        let time = self.source.time.lock().unwrap();
        let now = time.since.unwrap_or_else(|| self.source.clock.now());
        self.offset.saturating_add(now.saturating_sub(time.total))
    }
}

fn valid_image_len(len: usize) -> bool {
    len > 0 && len <= MAX_IMAGE_BYTES && len.is_multiple_of(PAGE_BYTES)
}

pub(crate) struct Image {
    bytes: Vec<u8>,
    monotonic_ns: u64,
}

impl Image {
    fn rewrite(&self, source: &[u8]) -> Result<Vec<u8>> {
        let wizer = Wizer::new();
        let (layout, _) = wizer.instrument_component(source)?;
        let mut state = ImageState {
            bytes: &self.bytes,
            memories: 0,
            globals: 0,
            stack_pointer: initial_stack_pointer(source)?,
        };
        // ImageState serves in-memory data. Its Wizer callbacks complete on the first poll.
        let component = wizer
            .snapshot_component(&layout, &mut state)
            .now_or_never()
            .context("checkpoint image rewrite unexpectedly suspended")??;
        ensure!(
            state.memories == 2 && state.globals == 1,
            "unexpected BEAM component layout"
        );

        Ok(component)
    }
}

fn image_engine(fuel: bool) -> wasmtime::Result<Engine> {
    Engine::new(engine_config(fuel).memory_guaranteed_dense_image_size(MAX_IMAGE_BYTES as u64))
}

fn mapped_digest(tag: &[u8; 32]) -> String {
    format!(
        "{:x}",
        Sha256::new()
            .chain_update(b"kettlecorn mapped snapshot v1")
            .chain_update(tag)
            .finalize()
    )
}

struct ImageState<'a> {
    bytes: &'a [u8],
    memories: usize,
    globals: usize,
    stack_pointer: i32,
}

fn initial_stack_pointer(source: &[u8]) -> Result<i32> {
    let mut stack_pointer = None;
    for section in Parser::new(0).parse_all(source) {
        let Payload::GlobalSection(globals) = section? else {
            continue;
        };
        for global in globals {
            let global = global?;
            if global.ty.mutable {
                let mut initializer = global.init_expr.get_operators_reader();
                ensure!(stack_pointer.is_none(), "unexpected mutable global");
                let Operator::I32Const { value } = initializer.read()? else {
                    anyhow::bail!("unexpected stack pointer initializer");
                };
                ensure!(
                    value > 0 && matches!(initializer.read()?, Operator::End),
                    "invalid stack pointer initializer"
                );
                stack_pointer = Some(value);
            }
        }
    }
    stack_pointer.ok_or_else(|| anyhow::anyhow!("missing initial stack pointer"))
}

impl ComponentInstanceState for ImageState<'_> {
    async fn call_func_ret_list_u8(
        &mut self,
        _: &str,
        _: &str,
        inspect: impl FnOnce(&[u8]) + Send,
    ) {
        self.memories += 1;
        inspect(self.bytes);
    }

    async fn call_func_ret_s32(&mut self, _: &str, _: &str) -> i32 {
        self.globals += 1;
        self.stack_pointer
    }

    async fn call_func_ret_s64(&mut self, _: &str, _: &str) -> i64 {
        panic!("unexpected i64 in pinned component layout");
    }

    async fn call_func_ret_f32(&mut self, _: &str, _: &str) -> u32 {
        panic!("unexpected f32 in pinned component layout");
    }

    async fn call_func_ret_f64(&mut self, _: &str, _: &str) -> u64 {
        panic!("unexpected f64 in pinned component layout");
    }
}

fn read_array<const N: usize>(input: &mut impl std::io::Read) -> Result<[u8; N]> {
    let mut bytes = [0; N];
    input.read_exact(&mut bytes)?;
    Ok(bytes)
}
