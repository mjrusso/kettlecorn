use super::{CheckpointImport, fd::FdStream};
use crate::engine::{
    Cancellation, ExecutionOutcome, GuestOptions, Runtime,
    snapshot::{PreparedImage, portable},
    streams::Streams,
};
use anyhow::{Context, Result, bail};
use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{Mutex, mpsc};

pub(super) fn prepare_import(
    runtime: Runtime,
    mut options: GuestOptions,
    import: CheckpointImport,
) -> Result<(PreparedImage, tempfile::TempDir)> {
    let container = options.root.parent().context("missing VM directory")?;
    let template = tempfile::tempdir_in(container)?;
    options.root = template.path().join("root");
    let prepared =
        portable::prepare_import(runtime, options, &import.path, import.digest, template);
    super::allocator::purge_import_buffers();
    prepared
}

pub(super) async fn save_local(
    runtime: Runtime,
    options: GuestOptions,
    path: PathBuf,
    timeout: Duration,
    cancel: Cancellation,
) -> Result<ExecutionOutcome> {
    let deadline = crate::engine::lifetime_deadline(options.max_lifetime)?;
    let (send, mut receive) = mpsc::channel::<Vec<u8>>(16);
    let mut stderr = FdStream::new(2)?;
    let diagnostics = async {
        while let Some(bytes) = receive.recv().await {
            if stderr.write_all(&bytes).await.is_err() {
                break;
            }
        }
    };
    let save = async {
        let capture = async {
            let vm = runtime
                .start_checkpointable_guest(options, deadline, send)
                .await?;
            let captured = vm.capture_checkpoint(timeout).await;
            let _ = vm.shutdown().await;
            captured
        };
        let captured = tokio::select! {
            biased;
            _ = crate::engine::expiration(deadline.map(Into::into)) => return Ok(ExecutionOutcome::Timeout),
            result = capture => result?,
        };
        let digest = report_export(captured.export_with_warning(&path).await?);
        let mut stdout = FdStream::new(1)?;
        stdout
            .write_all(format!("{}\n", super::digest_hex(&digest)).as_bytes())
            .await?;
        Ok(ExecutionOutcome::Exited { code: 0 })
    };
    tokio::select! {
        biased;
        _ = cancel.cancelled() => Ok(ExecutionOutcome::Cancelled),
        result = save_with_diagnostics(save, diagnostics, timeout) => result,
    }
}

pub(super) fn report_export((digest, warning): portable::Exported) -> [u8; 32] {
    use std::io::Write;

    if let Some(warning) = warning {
        let _ = writeln!(std::io::stderr(), "checkpoint: {warning:#}");
    }
    digest
}

// The deadline covers the save and digest delivery. Diagnostics that are
// still pending afterwards get a separate 100 ms drain.
async fn save_with_diagnostics(
    save: impl Future<Output = Result<ExecutionOutcome>>,
    diagnostics: impl Future<Output = ()>,
    timeout: Duration,
) -> Result<ExecutionOutcome> {
    let mut save = std::pin::pin!(tokio::time::timeout(timeout, save));
    let mut diagnostics = std::pin::pin!(diagnostics);
    let saved = tokio::select! {
        result = &mut save => {
            if result.is_ok() {
                let _ = tokio::time::timeout(Duration::from_millis(100), diagnostics).await;
            }
            result
        }
        () = &mut diagnostics => save.await,
    };
    saved.unwrap_or(Ok(ExecutionOutcome::Timeout))
}

fn restore_timed_out() -> ExecutionOutcome {
    ExecutionOutcome::Failed {
        error: anyhow::anyhow!("restore command timed out (--restore-timeout)"),
    }
}

pub(super) async fn restore_local(
    runtime: Runtime,
    options: GuestOptions,
    import: CheckpointImport,
    timeout: Option<Duration>,
    cancel: Cancellation,
) -> Result<ExecutionOutcome> {
    // The archive sets the restored guest's lifetime; reject an unusable
    // --timeout as a run would.
    crate::engine::lifetime_deadline(options.max_lifetime)?;
    let deadline = timeout
        .map(|timeout| {
            std::time::Instant::now()
                .checked_add(timeout)
                .context("restore timeout is too large")
        })
        .transpose()?
        .map(Into::into);
    let (mut streams, peer) = Streams::memory(NonZeroUsize::new(64 * 1024).unwrap());
    streams.stderr = Box::new(FdStream::new(2)?);
    let (reader, writer) = tokio::io::split(peer);
    let writer = Mutex::new(writer);
    let output = console(reader, &writer, FdStream::new(1)?, FdStream::new(2)?);
    let input = feed_input(&writer);
    tokio::pin!(output, input);
    tokio::select! {
        biased;
        _ = cancel.cancelled() => Ok(ExecutionOutcome::Cancelled),
        _ = crate::engine::expiration(deadline) => Ok(restore_timed_out()),
        stopped = async {
            let generation = import.generation;
            let (image, root) = crate::engine::snapshot::blocking("join checkpoint import", move || prepare_import(runtime, options, import)).await?;
            let (start, _) = image.start(root, generation);
            Ok::<_, anyhow::Error>(start.run(streams, cancel.clone()).await)
        } => {
            let outcome = stopped?;
            if matches!(outcome, ExecutionOutcome::Exited { .. }) {
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => return Ok(ExecutionOutcome::Cancelled),
                    _ = crate::engine::expiration(deadline) => return Ok(restore_timed_out()),
                    result = &mut output => result?,
                }
            }
            Ok(outcome)
        }
        result = &mut output => {
            result?;
            bail!("checkpoint console closed before guest exit");
        }
        result = &mut input => {
            result?;
            unreachable!();
        }
    }
}

async fn console<W: AsyncWrite + Unpin>(
    reader: impl tokio::io::AsyncRead + Unpin,
    writer: &Mutex<impl AsyncWrite + Unpin>,
    mut stdout: W,
    mut stderr: W,
) -> Result<()> {
    use crate::protocol::{self, Event};
    use crate::vm::transport::{check_frame_drain_limit, read_frame_body, read_frame_length};
    use tokio::io::AsyncBufReadExt;

    // Write each frame to stdout or stderr before reading the next, instead of
    // using the embedding API's output channels, which are bounded and may
    // discard chunks.
    let mut reader = tokio::io::BufReader::new(reader);
    while !reader.fill_buf().await?.is_empty() {
        let len = read_frame_length(&mut reader).await?;
        let payload_len = len - 1;
        let tag = reader.read_u8().await.context("read guest frame tag")?;
        let destination = match tag {
            protocol::STDOUT_TAG => Some(&mut stdout),
            protocol::STDERR_TAG => Some(&mut stderr),
            _ => None,
        };
        if let Some(destination) = destination {
            let payload_len = u64::from(payload_len);
            let copied = tokio::io::copy(&mut (&mut reader).take(payload_len), destination).await?;
            anyhow::ensure!(copied == payload_len, "truncated guest console frame");
            continue;
        }
        check_frame_drain_limit(len)?;
        let Some(frame) = read_frame_body(&mut reader, payload_len, tag).await? else {
            continue;
        };
        match protocol::event(&frame)? {
            Some(Event::LateLoad(module)) => {
                let message = format!("kettlecorn: {module} was loaded after preload\n");
                stderr.write_all(message.as_bytes()).await?;
            }
            Some(Event::HostCall { token, .. } | Event::RejectedHostCall(token)) => {
                let reply = protocol::reply(&token, Err(protocol::NO_HOST_HANDLER.into()))?;
                send_frame(writer, &reply).await?;
            }
            Some(Event::BootFailed) => bail!("guest applications failed to boot"),
            _ => {}
        }
    }
    Ok(())
}

#[tokio::test]
async fn console_streams_large_output_frames_and_skips_oversized_messages() {
    use crate::protocol::{MAX_FRAME_BYTES, MESSAGE_TAG, STDERR_TAG, STDOUT_TAG};

    let len = MAX_FRAME_BYTES + 1;
    let mut input = Vec::with_capacity(3 * (len + 5));
    for (tag, byte) in [(STDOUT_TAG, b'o'), (MESSAGE_TAG, 0), (STDERR_TAG, b'e')] {
        input.extend_from_slice(&((len + 1) as u32).to_be_bytes());
        input.push(tag);
        input.resize(input.len() + len, byte);
    }

    let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
    console(
        input.as_slice(),
        &Mutex::new(tokio::io::sink()),
        &mut stdout,
        &mut stderr,
    )
    .await
    .unwrap();
    assert_eq!(stdout.len(), len);
    assert_eq!(stderr.len(), len);
    assert!(stdout.iter().all(|byte| *byte == b'o'));
    assert!(stderr.iter().all(|byte| *byte == b'e'));
}

async fn feed_input(writer: &Mutex<impl AsyncWrite + Unpin>) -> Result<()> {
    let mut stdin = FdStream::new(0)?;
    let mut frame = [0; 8 * 1024];
    loop {
        let count = stdin.read(&mut frame[5..]).await?;
        crate::protocol::stdin_header(&mut frame[..5], count);
        send_frame(writer, &frame[..count + 5]).await?;
        if count == 0 {
            return std::future::pending().await;
        }
    }
}

async fn send_frame(writer: &Mutex<impl AsyncWrite + Unpin>, bytes: &[u8]) -> Result<()> {
    match writer.lock().await.write_all(bytes).await {
        Err(error) if error.kind() == std::io::ErrorKind::BrokenPipe => Ok(()),
        result => Ok(result?),
    }
}

#[tokio::test]
async fn save_succeeds_when_diagnostics_drain_past_the_deadline() {
    let save = async {
        tokio::time::sleep(Duration::from_millis(20)).await;
        Ok(ExecutionOutcome::Exited { code: 0 })
    };
    let outcome = save_with_diagnostics(save, std::future::pending(), Duration::from_millis(50))
        .await
        .unwrap();
    assert!(matches!(outcome, ExecutionOutcome::Exited { code: 0 }));
}
