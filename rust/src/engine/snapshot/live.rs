use super::gate::{CaptureGate, FramePosition, Release};
use super::{
    Checkpoint, Clock, Image, PreparedImage, ResumePoint, blocking, prepare_checkpoint_image, root,
    valid_image_len,
};
use crate::engine::{ComponentSource, GuestOptions, Runtime};
use anyhow::{Result, ensure};
use std::borrow::Borrow;
use std::fs::File;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tempfile::TempDir;
use wasmtime_wasi::HostMonotonicClock;

pub(crate) struct Inputs {
    pub(crate) identity: [u8; 32],
    guest: GuestOptions,
    source: Arc<ComponentSource>,
    cache: File,
    _temporary_cache: Option<TempDir>,
}

impl Inputs {
    pub(crate) fn new(
        identity: [u8; 32],
        guest: GuestOptions,
        source: Arc<ComponentSource>,
    ) -> Result<Self> {
        let (cache, temporary) = match guest.cache.open_checkpoint_cache(Some(&guest.root))? {
            Some(cache) => (cache, None),
            None => {
                let temporary = tempfile::tempdir()?;
                (File::open(temporary.path())?, Some(temporary))
            }
        };
        Ok(Self {
            identity,
            guest,
            source,
            cache,
            _temporary_cache: temporary,
        })
    }

    pub(crate) fn prepare(
        self: Arc<Self>,
        runtime: Runtime,
        checkpoint: &Checkpoint<impl Borrow<TempDir>>,
    ) -> Result<PreparedImage> {
        let mut guest = self.guest.clone();
        guest.root = checkpoint.root.borrow().path().join("root");
        let cut = &checkpoint.cut;
        let prepared = prepare_checkpoint_image(runtime, guest, &self.cache, cut, &self.source)?;
        Ok(PreparedImage {
            prepared,
            point: ResumePoint {
                monotonic_ns: cut.image.monotonic_ns,
                last_request: checkpoint.last_request,
            },
            inputs: self,
        })
    }
}

pub(crate) struct LiveCapture {
    root: PathBuf,
    clock: Clock,
    pub(crate) gate: Arc<CaptureGate>,
}

pub(crate) struct Cut {
    pub(super) image: Image,
    pub(super) fuel: Option<u64>,
    pub(super) lifetime: Option<Duration>,
}

#[derive(Debug)]
pub(crate) struct OpenResources;

impl std::fmt::Display for OpenResources {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("checkpoint has open WASI resources")
    }
}

impl std::error::Error for OpenResources {}

impl LiveCapture {
    pub(crate) fn new(root: PathBuf, clock: Clock) -> Self {
        Self {
            root,
            clock,
            gate: Arc::default(),
        }
    }

    pub(crate) async fn capture(
        &self,
        bytes: Result<&[u8], OpenResources>,
        position: FramePosition,
        fuel: Option<u64>,
        deadline: Option<Instant>,
    ) -> bool {
        let Some(attempt) = self.gate.take_approval(position) else {
            return false;
        };
        let last_request = attempt.id;
        let paused = matches!(&attempt.release, Release::Held(_)).then(|| self.clock.pause());
        let result = match bytes {
            Err(OpenResources) => Err(OpenResources.into()),
            Ok(bytes) if !valid_image_len(bytes.len()) => {
                Err(anyhow::anyhow!("invalid checkpoint image length"))
            }
            Ok(bytes) => {
                let image = Image {
                    monotonic_ns: self.clock.now(),
                    bytes: bytes.to_vec(),
                };
                let root = self.root.clone();
                blocking("join checkpoint root copy", move || {
                    copy_cut(root, image, fuel, deadline)
                })
                .await
            }
        };
        let captured = result.is_ok();
        let delivered = attempt
            .deliver
            .send(result.map(|(cut, template)| Checkpoint {
                cut: Arc::new(cut),
                root: Arc::new(template),
                last_request,
            }))
            .is_ok();
        if captured
            && delivered
            && let Release::Held(resume) = attempt.release
        {
            let _ = resume.await;
        }
        drop(paused);
        captured && delivered
    }
}

fn copy_cut(
    source: PathBuf,
    image: Image,
    fuel: Option<u64>,
    deadline: Option<Instant>,
) -> Result<(Cut, TempDir)> {
    ensure!(
        fuel != Some(0) && !deadline.is_some_and(|end| Instant::now() >= end),
        "checkpoint has exhausted its execution budget"
    );
    let template = tempfile::tempdir()?;
    let root = template.path().join("root");
    root::copy(&source, &root)?;
    let lifetime = deadline.map(|value| value.saturating_duration_since(Instant::now()));
    ensure!(
        lifetime != Some(Duration::ZERO),
        "checkpoint has exhausted its execution budget"
    );
    Ok((
        Cut {
            image,
            fuel,
            lifetime,
        },
        template,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::snapshot::{PAGE_BYTES, gate::PREFLIGHT_TIMEOUT};
    use std::num::NonZeroU32;
    use tokio::sync::oneshot;

    #[tokio::test]
    async fn a_cancelled_preflight_cannot_approve_the_next_attempt() {
        let root = tempfile::tempdir().unwrap();
        let capture = Arc::new(LiveCapture::new(root.path().to_owned(), Clock::new(0)));
        let position = FramePosition::default();
        capture.gate.publish(Some(position));
        let old = capture
            .gate
            .arm(NonZeroU32::new(1).unwrap(), Release::Immediately);
        assert!(
            capture
                .gate
                .preflight(position, NonZeroU32::new(1).unwrap())
                .await
        );
        drop(old);

        let mut current = capture
            .gate
            .arm(NonZeroU32::new(2).unwrap(), Release::Immediately);
        capture
            .capture(Err(OpenResources), position, None, None)
            .await;
        assert!(matches!(
            current.image.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        assert!(
            !capture
                .gate
                .preflight(position, NonZeroU32::new(1).unwrap())
                .await
        );
        assert!(
            capture
                .gate
                .preflight(position, NonZeroU32::new(2).unwrap())
                .await
        );
        capture
            .capture(Err(OpenResources), position, None, None)
            .await;
        assert!(current.image.try_recv().unwrap().is_err());
    }

    fn preflight_with_lagging_ack() -> (TempDir, Arc<LiveCapture>, FramePosition) {
        use std::os::unix::fs::DirBuilderExt;

        let root = tempfile::tempdir().unwrap();
        let guest_root = root.path().join("root");
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&guest_root)
            .unwrap();
        let capture = Arc::new(LiveCapture::new(guest_root, Clock::new(0)));
        let position = FramePosition {
            to_guest: 682,
            from_guest: 1028,
        };
        capture
            .gate
            .record_guest_output(position.from_guest as usize);
        capture.gate.publish(Some(FramePosition {
            from_guest: position.from_guest - 10,
            ..position
        }));
        (root, capture, position)
    }

    #[tokio::test]
    async fn live_preflight_accepts_a_late_ack_after_a_busy_transport() {
        let (_root, capture, position) = preflight_with_lagging_ack();
        let mut attempt = capture
            .gate
            .arm(NonZeroU32::new(1).unwrap(), Release::Immediately);
        let mut preflight = std::pin::pin!(
            capture
                .gate
                .preflight(position, NonZeroU32::new(1).unwrap())
        );
        assert!(futures_util::poll!(&mut preflight).is_pending());

        capture.gate.publish(None);
        assert!(futures_util::poll!(&mut preflight).is_pending());
        assert!(capture.gate.take_approval(position).is_none());
        capture.gate.publish(Some(position));
        assert!(preflight.await);
        capture
            .capture(Ok(&[0; PAGE_BYTES]), position, None, None)
            .await;
        attempt.image.try_recv().unwrap().unwrap();
    }

    #[tokio::test]
    async fn live_preflight_times_out_without_the_matching_ack() {
        let (_root, capture, position) = preflight_with_lagging_ack();
        let _attempt = capture
            .gate
            .arm(NonZeroU32::new(1).unwrap(), Release::Immediately);
        let start = tokio::time::Instant::now();
        assert!(
            !tokio::time::timeout(
                Duration::from_secs(2),
                capture
                    .gate
                    .preflight(position, NonZeroU32::new(1).unwrap())
            )
            .await
            .expect("preflight must stop waiting")
        );
        assert!(start.elapsed() >= PREFLIGHT_TIMEOUT);
        assert!(capture.gate.take_approval(position).is_none());
    }

    #[tokio::test]
    async fn dropping_or_replacing_an_attempt_invalidates_its_wait() {
        let (_root, capture, position) = preflight_with_lagging_ack();
        let first = capture
            .gate
            .arm(NonZeroU32::new(1).unwrap(), Release::Immediately);
        let mut preflight = std::pin::pin!(
            capture
                .gate
                .preflight(position, NonZeroU32::new(1).unwrap())
        );
        assert!(futures_util::poll!(&mut preflight).is_pending());
        drop(first);
        assert!(matches!(
            futures_util::poll!(&mut preflight),
            std::task::Poll::Ready(false)
        ));

        let _second = capture
            .gate
            .arm(NonZeroU32::new(2).unwrap(), Release::Immediately);
        let mut preflight = std::pin::pin!(
            capture
                .gate
                .preflight(position, NonZeroU32::new(2).unwrap())
        );
        assert!(futures_util::poll!(&mut preflight).is_pending());
        let _third = capture
            .gate
            .arm(NonZeroU32::new(3).unwrap(), Release::Immediately);
        capture.gate.publish(Some(position));
        assert!(matches!(
            futures_util::poll!(&mut preflight),
            std::task::Poll::Ready(false)
        ));
        assert!(capture.gate.take_approval(position).is_none());
        assert!(
            capture
                .gate
                .preflight(position, NonZeroU32::new(3).unwrap())
                .await
        );
    }
}
