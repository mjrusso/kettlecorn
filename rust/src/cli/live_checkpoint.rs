use super::CheckpointImport;
use crate::engine::{
    Cancellation, ExecutionOutcome, GuestOptions, Runtime,
    snapshot::gate::{Attempt, CaptureGate, FramePosition, Release},
    snapshot::live::OpenResources,
    snapshot::{Checkpoint, blocking, portable, prepare_checkpoint_source},
    streams::Streams,
};
use anyhow::{Context, Result, ensure};
use futures_util::{StreamExt, pin_mut, stream};
use serde::{Deserialize, Serialize};
use std::num::{NonZeroU32, NonZeroUsize};
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, copy};
use tokio::net::UnixStream;
use tokio::sync::oneshot;

const MAX_CONTROL_BYTES: u32 = 8192;

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum Command {
    Arm {
        id: NonZeroU32,
        hold: bool,
        path: PathBuf,
    },
    Ack {
        input: u64,
        output: u64,
    },
    Settle {
        id: NonZeroU32,
    },
    Abort {
        id: NonZeroU32,
    },
    Resume {
        id: NonZeroU32,
    },
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Reply {
    Ready {
        id: u32,
    },
    Armed {
        id: NonZeroU32,
    },
    Saved {
        id: NonZeroU32,
        digest: String,
    },
    Failed {
        id: NonZeroU32,
        reason: FailureReason,
    },
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum FailureReason {
    ArmRejected,
    NotPaused,
    CaptureRefused,
    OpenResources,
    DestinationExists,
    WriteFailed,
}

pub(super) async fn run(
    runtime: Runtime,
    options: GuestOptions,
    import: Option<CheckpointImport>,
    host: Streams,
    control: UnixStream,
    cancel: Cancellation,
) -> Result<ExecutionOutcome> {
    let (start, checkpoint) = blocking("join live checkpoint preparation", move || {
        if let Some(import) = import {
            let generation = import.generation;
            let (image, root) = super::checkpoint::prepare_import(runtime, options, import)?;
            let (start, inputs) = image.start(root, generation);
            Ok::<_, anyhow::Error>(start.checkpointable(inputs))
        } else {
            Ok(prepare_checkpoint_source(runtime, options)?)
        }
    })
    .await?;
    let identity = checkpoint.inputs.identity;
    let gate = checkpoint.live.gate.clone();
    let last_request = start.last_request();
    let (mut streams, peer) =
        Streams::memory_with_gate(NonZeroUsize::new(64 * 1024).unwrap(), Some(gate.clone()));
    streams.stderr = host.stderr;
    let (mut from_guest, mut to_guest) = tokio::io::split(peer);
    let mut stdin = Pin::from(host.stdin.async_stream());
    let mut stdout = Pin::from(host.stdout.async_stream());

    let egress = copy(&mut from_guest, &mut stdout);
    tokio::pin!(egress);
    tokio::select! {
        biased;
        result = start.execute(streams, cancel, Some(checkpoint.live)) => {
            let outcome = result?;
            if matches!(outcome, ExecutionOutcome::Exited { .. }) {
                (&mut egress).await?;
            }
            Ok(outcome)
        }
        result = copy(&mut stdin, &mut to_guest) => {
            result?;
            Ok(ExecutionOutcome::Cancelled)
        }
        result = &mut egress => {
            result?;
            anyhow::bail!("live checkpoint output closed before guest exit")
        }
        result = supervise(control, gate, identity, last_request) => result,
    }
}

type ArchiveWriter = tokio::task::JoinHandle<Result<[u8; 32]>>;

enum CheckpointState {
    Idle,
    Capturing {
        attempt: Attempt,
        release: Release<oneshot::Sender<()>>,
        path: PathBuf,
    },
    Writing {
        id: NonZeroU32,
        writer: ArchiveWriter,
        release: Release<oneshot::Sender<()>>,
    },
    Discarding(ArchiveWriter),
    Paused {
        id: NonZeroU32,
        _release: oneshot::Sender<()>,
    },
}

impl CheckpointState {
    fn abort(&mut self, id: NonZeroU32) {
        match self {
            Self::Capturing { attempt, .. } if attempt.id == id => *self = Self::Idle,
            Self::Paused { id: paused, .. } if *paused == id => *self = Self::Idle,
            Self::Writing { id: writing, .. } if *writing == id => {
                let Self::Writing { writer, .. } = std::mem::replace(self, Self::Idle) else {
                    unreachable!()
                };
                *self = Self::Discarding(writer);
            }
            _ => {}
        }
    }
}

async fn supervise(
    socket: UnixStream,
    gate: Arc<CaptureGate>,
    identity: [u8; 32],
    mut last_request: u32,
) -> Result<ExecutionOutcome> {
    let (input, mut output) = socket.into_split();
    let commands = stream::try_unfold(input, |mut input| async {
        let command = read_command(&mut input).await?;
        Ok::<_, anyhow::Error>(Some((command, input)))
    });
    pin_mut!(commands);
    let mut state = CheckpointState::Idle;
    send(&mut output, Reply::Ready { id: last_request }).await?;

    loop {
        tokio::select! {
            command = commands.next() => match command.context("live checkpoint control closed")?? {
                Command::Arm { id, hold, path } => {
                    let reply = if id.get() > last_request && matches!(state, CheckpointState::Idle) && path.is_absolute() {
                        last_request = id.get();
                        gate.publish(None);
                        let (release, resume) = if hold {
                            let (release, resume) = oneshot::channel();
                            (Release::Held(release), Release::Held(resume))
                        } else {
                            (Release::Immediately, Release::Immediately)
                        };
                        state = CheckpointState::Capturing { attempt: gate.arm(id, resume), release, path };
                        Reply::Armed { id }
                    } else {
                        Reply::Failed { id, reason: FailureReason::ArmRejected }
                    };
                    send(&mut output, reply).await?;
                }
                Command::Ack { input, output } => {
                    if matches!(state, CheckpointState::Capturing { .. }) {
                        gate.publish(Some(FramePosition { to_guest: input, from_guest: output }));
                    }
                }
                Command::Settle { id } => {
                    if let CheckpointState::Capturing { attempt, .. } = &mut state
                        && attempt.id == id
                    {
                        // A successful capture delivers its image before the guest replies.
                        let cut = attempt.image.try_recv().unwrap_or_else(|_| Err(anyhow::anyhow!("guest declined the checkpoint")));
                        if let Some(reply) = start_write(&mut state, &gate, identity, cut) {
                            send(&mut output, reply).await?;
                        }
                    }
                }
                Command::Abort { id } => {
                    state.abort(id);
                }
                Command::Resume { id } => {
                    if matches!(state, CheckpointState::Paused { id: paused, .. } if paused == id) {
                        state = CheckpointState::Idle;
                    } else {
                        send(&mut output, Reply::Failed { id, reason: FailureReason::NotPaused }).await?;
                    }
                }
            },
            reply = advance(&mut state, &gate, identity) => {
                if let Some(reply) = reply {
                    send(&mut output, reply).await?;
                }
            }
        }
    }
}

async fn advance(
    state: &mut CheckpointState,
    gate: &CaptureGate,
    identity: [u8; 32],
) -> Option<Reply> {
    match state {
        CheckpointState::Capturing { attempt, .. } => {
            let cut = (&mut attempt.image)
                .await
                .context("live checkpoint ended")
                .and_then(|cut| cut);
            start_write(state, gate, identity, cut)
        }
        CheckpointState::Writing {
            id,
            writer,
            release,
        } => {
            let result = writer
                .await
                .context("join checkpoint writer")
                .and_then(|digest| digest);
            let id = *id;
            let release = std::mem::replace(release, Release::Immediately);
            *state = CheckpointState::Idle;
            Some(match result {
                Ok(digest) => {
                    if let Release::Held(release) = release {
                        *state = CheckpointState::Paused {
                            id,
                            _release: release,
                        };
                    }
                    Reply::Saved {
                        id,
                        digest: super::digest_hex(&digest),
                    }
                }
                Err(error) => {
                    drop(release);
                    failed(id, write_failure_reason(&error), error)
                }
            })
        }
        CheckpointState::Discarding(writer) => {
            let _ = writer.await;
            *state = CheckpointState::Idle;
            None
        }
        _ => std::future::pending().await,
    }
}

fn start_write(
    state: &mut CheckpointState,
    gate: &CaptureGate,
    identity: [u8; 32],
    cut: Result<Checkpoint>,
) -> Option<Reply> {
    let CheckpointState::Capturing {
        attempt,
        release,
        path,
    } = std::mem::replace(state, CheckpointState::Idle)
    else {
        unreachable!()
    };
    let id = attempt.id;
    drop(attempt);
    gate.publish(None);
    match cut {
        Ok(checkpoint) => {
            let writer = tokio::task::spawn_blocking(move || {
                portable::export(&path, identity, &checkpoint).map(super::checkpoint::report_export)
            });
            *state = CheckpointState::Writing {
                id,
                writer,
                release,
            };
            None
        }
        Err(error) => {
            let reason = if error.is::<OpenResources>() {
                FailureReason::OpenResources
            } else {
                FailureReason::CaptureRefused
            };
            Some(failed(id, reason, error))
        }
    }
}

fn write_failure_reason(error: &anyhow::Error) -> FailureReason {
    if error
        .downcast_ref::<tempfile::PersistError>()
        .is_some_and(|error| error.error.kind() == std::io::ErrorKind::AlreadyExists)
    {
        FailureReason::DestinationExists
    } else {
        FailureReason::WriteFailed
    }
}

fn failed(id: NonZeroU32, reason: FailureReason, error: anyhow::Error) -> Reply {
    use std::io::Write;

    let _ = writeln!(std::io::stderr(), "live checkpoint: {error:#}");
    Reply::Failed { id, reason }
}

async fn read_command(input: &mut (impl AsyncRead + Unpin)) -> Result<Command> {
    let length = input.read_u32().await?;
    ensure!(
        length <= MAX_CONTROL_BYTES,
        "checkpoint control packet exceeds its limit"
    );
    let mut bytes = vec![0; length as usize];
    input.read_exact(&mut bytes).await?;
    Ok(serde_json::from_slice(&bytes)?)
}

async fn send(output: &mut (impl AsyncWrite + Unpin), reply: Reply) -> Result<()> {
    let bytes = serde_json::to_vec(&reply)?;
    output.write_u32(bytes.len() as u32).await?;
    output.write_all(&bytes).await?;
    Ok(())
}

#[tokio::test]
async fn abort_releases_the_guest_and_keeps_the_writer_until_it_finishes() {
    let (release, mut resume) = oneshot::channel();
    let (finish, finished) = oneshot::channel();
    let writer = tokio::task::spawn_blocking(move || {
        finished.blocking_recv()?;
        Ok([0; 32])
    });
    let mut state = CheckpointState::Writing {
        id: NonZeroU32::MIN,
        writer,
        release: Release::Held(release),
    };
    state.abort(NonZeroU32::MIN);
    assert!(matches!(
        resume.try_recv(),
        Err(oneshot::error::TryRecvError::Closed)
    ));
    assert!(matches!(state, CheckpointState::Discarding(_)));
    let gate = CaptureGate::default();
    assert!(futures_util::poll!(std::pin::pin!(advance(&mut state, &gate, [0; 32]))).is_pending());
    finish.send(()).unwrap();
    let reply = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        advance(&mut state, &gate, [0; 32]),
    )
    .await
    .unwrap();
    assert!(reply.is_none());
    assert!(matches!(state, CheckpointState::Idle));
}

#[test]
fn control_commands_require_a_nonzero_request_id() {
    for mut command in [
        serde_json::json!({"type": "arm", "id": 0, "hold": false, "path": "/checkpoint.kc"}),
        serde_json::json!({"type": "settle", "id": 0}),
        serde_json::json!({"type": "abort", "id": 0}),
        serde_json::json!({"type": "resume", "id": 0}),
    ] {
        assert!(serde_json::from_value::<Command>(command.clone()).is_err());
        command["id"] = serde_json::json!(1);
        assert!(serde_json::from_value::<Command>(command).is_ok());
    }
}
