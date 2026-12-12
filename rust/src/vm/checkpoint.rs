use super::{DEFAULT_TIMEOUT, Vm, VmOptions, transport};
use crate::engine::snapshot::{
    Checkpoint, PreparedImage, RestoreGeneration, blocking, gate::Release, live::Inputs, portable,
    prepare_checkpoint_source,
};
use crate::engine::{CheckpointCapture, Start};
use crate::{Error, Runtime, Value};
use anyhow::{Context, anyhow};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::oneshot;
use tokio::time::{Instant, timeout, timeout_at};

pub(super) struct CheckpointSource {
    inputs: Arc<Inputs>,
    options: VmOptions,
}

impl CheckpointSource {
    pub(super) fn new(inputs: Arc<Inputs>, options: VmOptions) -> Self {
        Self { inputs, options }
    }
}

/// A captured live checkpoint that can be exported or prepared locally.
pub struct CapturedCheckpoint {
    runtime: Runtime,
    options: VmOptions,
    inputs: Arc<Inputs>,
    checkpoint: Checkpoint,
}

/// A checkpoint ready to restore. The caller assigns a generation to each
/// restored VM.
///
/// A checkpoint prepared from a local capture starts each restored VM with the
/// source VM's [`VmOptions`], including its host functions and its `events`,
/// `stdout`, `stderr`, and `late_loads` senders, so output from several
/// restored VMs arrives on the same channels. To use different options, export
/// the checkpoint and import it with [`Runtime::import_checkpoint`].
#[derive(Clone)]
pub struct PreparedCheckpoint {
    runtime: Runtime,
    options: VmOptions,
    image: PreparedImage,
    template: Arc<tempfile::TempDir>,
}

impl PreparedCheckpoint {
    /// Starts a restored VM with a generation in `0..4_194_304`.
    ///
    /// Reserve a new generation before every start attempt. The generation
    /// alone selects the ranges for new references and unique integers, so
    /// use each generation once within a lineage: every checkpoint descended
    /// from one original VM, including checkpoints taken by restored VMs.
    ///
    /// Returns [`Error::Checkpoint`] for a generation outside that range and
    /// [`Error::BootDeadline`] if the start exceeds the `boot_timeout` of the
    /// options the checkpoint was captured or imported with.
    pub async fn start(&self, generation: u32) -> Result<Vm, Error> {
        let generation = RestoreGeneration::new(generation).map_err(Error::Checkpoint)?;
        tokio::time::timeout(self.options.boot_timeout, self.start_vm(generation))
            .await
            .map_err(|_| Error::BootDeadline)?
    }

    async fn start_vm(&self, generation: RestoreGeneration) -> Result<Vm, Error> {
        let image = self.image.clone();
        let template = self.template.clone();
        let (start, capture) = blocking("join restored VM preparation", move || {
            image.start_copy(&template, generation)
        })
        .await
        .map_err(Error::Checkpoint)?;
        self.runtime
            .start_prepared(self.options.clone(), start, Some(capture))
            .await
    }
}

/// Holds a checkpointable VM at its capture point until resumed or dropped.
pub struct PausedVm {
    release: oneshot::Sender<()>,
    reply: transport::Response,
}

impl PausedVm {
    /// Releases the source VM and waits up to five seconds for the guest's
    /// checkpoint reply. The VM accepts new requests after that reply.
    ///
    /// Returns [`Error::Deadline`] if the reply does not arrive in time and
    /// [`Error::Stopped`] if the VM stopped.
    pub async fn resume(self) -> Result<(), Error> {
        drop(self.release);
        timeout(DEFAULT_TIMEOUT, self.reply)
            .await
            .map_err(|_| Error::Deadline)?
            .map_err(|_| Error::Stopped)??;
        Ok(())
    }
}

impl CapturedCheckpoint {
    /// Writes a checkpoint to `path`, which must not exist, and returns its
    /// SHA-256 digest. Returns [`Error::Checkpoint`] on failure.
    ///
    /// The write has no deadline. Keep the archive private. Supply the digest
    /// through trusted host configuration. The method returns the digest
    /// once the archive is published, even if syncing its parent directory fails.
    pub async fn export(&self, path: impl AsRef<Path>) -> Result<[u8; 32], Error> {
        self.export_with_warning(path)
            .await
            .map(|(digest, _)| digest)
    }

    pub(crate) async fn export_with_warning(
        &self,
        path: impl AsRef<Path>,
    ) -> Result<portable::Exported, Error> {
        let path = std::path::absolute(path).map_err(|error| Error::Checkpoint(error.into()))?;
        let identity = self.inputs.identity;
        let checkpoint = self.checkpoint.clone();
        blocking("join checkpoint export", move || {
            portable::export(&path, identity, &checkpoint)
        })
        .await
        .map_err(Error::Checkpoint)
    }

    /// Prepares the image for repeated local starts.
    pub async fn prepare(self) -> Result<PreparedCheckpoint, Error> {
        let runtime = self.runtime.clone();
        let inputs = self.inputs.clone();
        let checkpoint = self.checkpoint;
        let template = checkpoint.root.clone();
        let image = blocking("join checkpoint preparation", move || {
            inputs.prepare(runtime, &checkpoint)
        })
        .await
        .map_err(Error::Checkpoint)?;
        Ok(PreparedCheckpoint {
            runtime: self.runtime,
            options: self.options,
            image,
            template,
        })
    }
}

impl Runtime {
    /// Like [`Runtime::start`], but the VM supports [`Vm::checkpoint`],
    /// [`Vm::capture_checkpoint`], and [`Vm::pause_checkpoint`]. Start from
    /// [`VmOptions::checkpointable`] so the VM cannot grow past the 128 MiB
    /// a capture accepts.
    ///
    /// `boot_timeout` covers preparation and boot. Returns
    /// [`Error::InvalidRuntime`] if the runtime lacks checkpoint support and
    /// [`Error::Checkpoint`] if an explicitly configured cache directory is
    /// unusable.
    pub async fn start_checkpointable(&self, options: VmOptions) -> Result<Vm, Error> {
        options.validate()?;
        tokio::time::timeout(options.boot_timeout, async {
            let (start, capture) = self.prepare_checkpointable(options.clone()).await?;
            self.start_prepared(options, start, Some(capture)).await
        })
        .await
        .map_err(|_| Error::BootDeadline)?
    }

    pub(crate) async fn prepare_checkpointable(
        &self,
        options: VmOptions,
    ) -> Result<(Start, CheckpointCapture), Error> {
        let runtime = self.clone();
        tokio::task::spawn_blocking(move || {
            let (root, guest) = runtime.vm_root(&options)?;
            let (start, capture) = prepare_checkpoint_source(runtime, guest)?;
            Ok((start.with_owned_root(root), capture))
        })
        .await
        .context("join checkpointable VM preparation")
        .map_err(Error::Boot)?
    }

    /// Starts a checkpointable VM in a root the caller owns, with no host functions.
    #[cfg(feature = "cli")]
    pub(crate) async fn start_checkpointable_guest(
        &self,
        guest: crate::engine::GuestOptions,
        deadline: Option<std::time::Instant>,
        stderr: tokio::sync::mpsc::Sender<Vec<u8>>,
    ) -> Result<Vm, Error> {
        let runtime = self.clone();
        let options = VmOptions {
            stderr: Some(stderr),
            ..VmOptions::default()
        };
        let (start, capture) =
            tokio::task::spawn_blocking(move || prepare_checkpoint_source(runtime, guest))
                .await
                .context("join checkpointable VM preparation")
                .map_err(Error::Boot)??;
        self.start_prepared(
            options,
            start.with_lifetime_deadline(deadline),
            Some(capture),
        )
        .await
    }

    /// Verifies an export and prepares it for repeated starts at this destination.
    ///
    /// Supply the expected SHA-256 digest from trusted configuration. Match the
    /// source runtime build, platform, guest arguments and environment,
    /// filesystem access, network grants, preload mode, and guest memory, fuel,
    /// and lifetime limits. [`VmOptions::checkpointable`] selects 128 MiB,
    /// matching the Elixir and CLI checkpoint defaults.
    /// Leave `options.app_dir` unset because the archive supplies the
    /// application. The destination can choose its boot timeout,
    /// pending-request limit, host callbacks, and output configuration.
    /// `VmOptions` cannot set guest schedulers, applications, code paths,
    /// environment, or emulator flags, so archives captured with Elixir's
    /// `:schedulers`, `:apps`, `:code_paths`, `:env`, or `:emulator_flags`
    /// changed from their defaults cannot be imported.
    ///
    /// Returns [`Error::InvalidOptions`] if `app_dir` is set, and
    /// [`Error::Checkpoint`] if the digest differs, any requirement above does not
    /// match this runtime and `options`, or an explicitly configured cache
    /// directory is unusable.
    pub async fn import_checkpoint(
        &self,
        options: VmOptions,
        path: impl AsRef<Path>,
        expected_digest: [u8; 32],
    ) -> Result<PreparedCheckpoint, Error> {
        options.validate()?;
        if options.app_dir.is_some() {
            return Err(Error::InvalidOptions(anyhow!(
                "the checkpoint supplies the application"
            )));
        }
        let path = std::path::absolute(path).map_err(|error| Error::Checkpoint(error.into()))?;
        let runtime = self.clone();
        let startup = options.clone();
        let (image, template) = blocking("join checkpoint import", move || {
            let template = tempfile::tempdir()?;
            let guest = Self::guest_options(&startup, template.path().join("root"));
            portable::prepare_import(runtime, guest, &path, expected_digest, template)
        })
        .await
        .map_err(Error::Checkpoint)?;
        Ok(PreparedCheckpoint {
            runtime: self.clone(),
            options,
            image,
            template: Arc::new(template),
        })
    }
}

impl Vm {
    /// Captures a running VM and prepares the image for independent local restores.
    ///
    /// The VM rejects new requests during capture. It resumes after copying
    /// memory and the private root, or after a refusal or cancellation.
    ///
    /// Requires a VM started with [`Runtime::start_checkpointable`] or
    /// restored from a checkpoint; other VMs return [`Error::Checkpoint`].
    ///
    /// Capture fails with [`Error::Checkpoint`] and the source keeps running if
    /// linear memory exceeds 128 MiB, the guest holds open files, sockets, or
    /// HTTP requests, or the VM exceeds the other
    /// [capture limits](https://github.com/mjrusso/kettlecorn/blob/main/host/guides/checkpoints.md#capture-limits).
    /// Start with [`VmOptions::checkpointable`] to enforce the memory limit
    /// while the VM runs.
    ///
    /// The timeout covers waiting for other checkpoints, draining requests,
    /// copying VM state and receiving the guest reply. A copy in progress may
    /// finish after the deadline and its result is discarded. Image
    /// preparation runs after the timed capture. A timeout while waiting to
    /// capture can return [`Error::RequestsUnsettled`] or [`Error::Deadline`].
    /// `RequestsUnsettled` usually means earlier requests did not drain.
    /// Concurrent checkpoints can also affect which error is returned.
    ///
    /// From the time the checkpoint call starts waiting to capture, the VM
    /// rejects new requests with [`Error::CheckpointInProgress`], including
    /// while earlier requests drain. Once the host starts sending the
    /// checkpoint request to the guest, the VM keeps rejecting requests
    /// until the guest replies or the VM stops, even if the caller stops waiting.
    ///
    /// Each restore gets its own root and the fuel and lifetime remaining at
    /// capture.
    ///
    /// Returns [`Error::RequestIdsExhausted`] if the VM has used every request
    /// ID, and [`Error::Stopped`] if the VM stops before the capture finishes.
    pub async fn checkpoint(&self, timeout: Duration) -> Result<PreparedCheckpoint, Error> {
        self.capture_checkpoint(timeout).await?.prepare().await
    }

    /// Captures a checkpoint for preparation or export, then releases the source.
    ///
    /// Uses the same capture deadline as [`Vm::checkpoint`].
    pub async fn capture_checkpoint(&self, timeout: Duration) -> Result<CapturedCheckpoint, Error> {
        let deadline = capture_deadline(timeout)?;
        let (checkpoint, reply) = self.capture(deadline, Release::Immediately).await?;
        timeout_at(deadline, reply)
            .await
            .map_err(|_| Error::Deadline)?
            .map_err(|_| Error::Stopped)??;
        Ok(checkpoint)
    }

    /// Captures a checkpoint and leaves the source VM paused.
    ///
    /// The timeout covers the capture, not the pause. While paused, the VM
    /// rejects new requests with [`Error::CheckpointInProgress`], guest timers
    /// pause, and the host lifetime limit keeps counting. Drop the handle to
    /// release the VM, or call [`PausedVm::resume`] to wait for it to accept
    /// requests. To stop the paused VM, call [`Vm::shutdown`] while holding the
    /// handle.
    pub async fn pause_checkpoint(
        &self,
        timeout: Duration,
    ) -> Result<(CapturedCheckpoint, PausedVm), Error> {
        let deadline = capture_deadline(timeout)?;
        let (release, resume) = oneshot::channel();
        let (checkpoint, reply) = self.capture(deadline, Release::Held(resume)).await?;
        Ok((checkpoint, PausedVm { release, reply }))
    }

    async fn capture(
        &self,
        deadline: Instant,
        release: Release<oneshot::Receiver<()>>,
    ) -> Result<(CapturedCheckpoint, transport::Response), Error> {
        let (mut attempt, mut reply) = self.client.checkpoint(deadline, release).await?;
        let (checkpoint, reply) = timeout_at(deadline, async {
            let parked = tokio::select! {
                biased;
                result = &mut attempt.image => result,
                response = &mut reply => {
                    return Err(checkpoint_refusal(response.map_err(|_| Error::Stopped)??));
                }
            };
            let Ok(Ok(parked)) = parked else {
                let reply = reply.await.map_err(|_| Error::Stopped)??;
                return Err(match parked {
                    Ok(Err(error)) => Error::Checkpoint(error),
                    _ => checkpoint_refusal(reply),
                });
            };
            Ok((parked, reply))
        })
        .await
        .map_err(|_| Error::Deadline)??;

        let source = self
            .checkpoint
            .as_ref()
            .expect("checkpoint admission requires a checkpoint source");
        let checkpoint = CapturedCheckpoint {
            runtime: self.runtime.clone(),
            options: source.options.clone(),
            inputs: source.inputs.clone(),
            checkpoint,
        };
        Ok((checkpoint, reply))
    }
}

fn capture_deadline(budget: Duration) -> Result<Instant, Error> {
    Instant::now().checked_add(budget).ok_or_else(|| {
        Error::InvalidRequest(anyhow!("checkpoint deadline exceeds the clock range"))
    })
}

fn checkpoint_refusal(reply: Value) -> Error {
    let reason = reply
        .into_pair()
        .ok()
        .and_then(|(_, result)| result.into_pair().ok())
        .and_then(|(_, reason)| reason.as_atom().map(str::to_owned));
    Error::Checkpoint(match reason {
        Some(reason) => anyhow!("guest declined the checkpoint ({reason})"),
        None => anyhow!("guest declined the checkpoint"),
    })
}
