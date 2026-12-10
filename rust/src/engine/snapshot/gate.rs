use super::Checkpoint;
use std::num::NonZeroU32;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{Notify, oneshot};

// This runs after the guest's 1 s worker-parking wait. Keep the extra pause
// short relative to the 30 s default checkpoint timeout in Elixir and the CLI.
pub(super) const PREFLIGHT_TIMEOUT: Duration = Duration::from_millis(250);

pub(crate) enum Release<T> {
    Immediately,
    Held(T),
}

pub(crate) struct Attempt {
    gate: Arc<CaptureGate>,
    pub(crate) id: NonZeroU32,
    pub(crate) image: oneshot::Receiver<anyhow::Result<Checkpoint>>,
}

impl Drop for Attempt {
    fn drop(&mut self) {
        self.gate.cancel(self.id);
    }
}

/// Byte counts of protocol frames, including length prefixes, in each direction.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct FramePosition {
    pub(crate) to_guest: u64,
    pub(crate) from_guest: u64,
}

/// Approves a capture only when the guest's frame counters equal the host
/// transport's idle position: every frame sent to the guest was handled, and
/// every frame the guest emitted, including relayed stdout, was read. A change
/// in the published position after approval revokes it until the guest
/// matches again.
#[derive(Default)]
pub(crate) struct CaptureGate {
    state: Mutex<State>,
    changed: Notify,
}

#[derive(Default)]
struct State {
    idle_at: Option<FramePosition>,
    guest_stdout: u64,
    phase: Phase,
}

#[derive(Default)]
enum Phase {
    #[default]
    Idle,
    Armed(Pending),
    Approved(Pending, FramePosition),
    Disabled,
}

pub(super) struct Pending {
    pub(super) id: NonZeroU32,
    pub(super) release: Release<oneshot::Receiver<()>>,
    pub(super) deliver: oneshot::Sender<anyhow::Result<Checkpoint>>,
}

impl State {
    fn matches(&self, position: FramePosition) -> bool {
        self.idle_at == Some(position) && self.guest_stdout == position.from_guest
    }
}

impl CaptureGate {
    pub(crate) fn record_guest_output(&self, bytes: usize) {
        let mut state = self.state.lock().unwrap();
        state.guest_stdout = state.guest_stdout.saturating_add(bytes as u64);
        self.changed.notify_waiters();
    }

    pub(crate) fn publish(&self, idle_at: Option<FramePosition>) {
        let mut state = self.state.lock().unwrap();
        if state.idle_at != idle_at {
            state.idle_at = idle_at;
            state.phase = match std::mem::take(&mut state.phase) {
                Phase::Approved(attempt, _) => Phase::Armed(attempt),
                phase => phase,
            };
            self.changed.notify_waiters();
        }
    }

    pub(crate) fn disable(&self) {
        self.state.lock().unwrap().phase = Phase::Disabled;
        self.changed.notify_waiters();
    }

    pub(crate) fn arm(
        self: &Arc<Self>,
        id: NonZeroU32,
        release: Release<oneshot::Receiver<()>>,
    ) -> Attempt {
        let (deliver, image) = oneshot::channel();
        let mut state = self.state.lock().unwrap();
        // A disabled gate drops the sender so the caller can wait for the guest reply.
        if !matches!(state.phase, Phase::Disabled) {
            state.phase = Phase::Armed(Pending {
                id,
                release,
                deliver,
            });
            self.changed.notify_waiters();
        }
        Attempt {
            gate: self.clone(),
            id,
            image,
        }
    }

    fn cancel(&self, id: NonZeroU32) {
        let mut state = self.state.lock().unwrap();
        if matches!(&state.phase, Phase::Armed(attempt) | Phase::Approved(attempt, _) if attempt.id == id)
        {
            state.phase = Phase::Idle;
            self.changed.notify_waiters();
        }
    }

    pub(crate) async fn preflight(&self, position: FramePosition, id: NonZeroU32) -> bool {
        tokio::time::timeout(PREFLIGHT_TIMEOUT, self.wait_and_approve(position, id))
            .await
            .unwrap_or(false)
    }

    pub(crate) async fn wait_and_approve(&self, position: FramePosition, id: NonZeroU32) -> bool {
        loop {
            let changed = self.changed.notified();
            {
                let mut state = self.state.lock().unwrap();
                if !matches!(&state.phase, Phase::Armed(attempt) if attempt.id == id)
                    || state.guest_stdout > position.from_guest
                    || state.idle_at.is_some_and(|idle| {
                        idle.to_guest != position.to_guest || idle.from_guest > position.from_guest
                    })
                {
                    return false;
                }
                if state.matches(position)
                    && let Phase::Armed(attempt) = std::mem::take(&mut state.phase)
                {
                    state.phase = Phase::Approved(attempt, position);
                    return true;
                }
            }
            changed.await;
        }
    }

    pub(in crate::engine::snapshot) fn take_approval(
        &self,
        position: FramePosition,
    ) -> Option<Pending> {
        let mut state = self.state.lock().unwrap();
        state.phase = match std::mem::take(&mut state.phase) {
            Phase::Approved(attempt, approved) => {
                if approved == position && state.matches(position) {
                    return Some(attempt);
                }
                Phase::Armed(attempt)
            }
            phase => phase,
        };
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::FutureExt;

    #[tokio::test]
    async fn a_different_input_or_ahead_output_refuses_without_waiting() {
        let barrier = Arc::<CaptureGate>::default();
        let _image = barrier.arm(NonZeroU32::MIN, Release::Immediately);
        let position = FramePosition {
            to_guest: 682,
            from_guest: 1028,
        };
        for idle in [
            FramePosition {
                to_guest: 681,
                ..position
            },
            FramePosition {
                from_guest: 1029,
                ..position
            },
        ] {
            barrier.publish(Some(idle));
            assert_eq!(
                barrier
                    .wait_and_approve(position, NonZeroU32::MIN)
                    .now_or_never(),
                Some(false),
            );
        }
    }

    #[tokio::test]
    async fn preflight_waits_for_the_first_ack_and_for_relayed_output() {
        let barrier = Arc::<CaptureGate>::default();
        let _image = barrier.arm(NonZeroU32::MIN, Release::Immediately);
        let position = FramePosition {
            to_guest: 682,
            from_guest: 1028,
        };
        let mut wait = std::pin::pin!(barrier.wait_and_approve(position, NonZeroU32::MIN));
        assert!(futures_util::poll!(&mut wait).is_pending());

        barrier.publish(Some(position));
        assert!(futures_util::poll!(&mut wait).is_pending());

        barrier.record_guest_output(1028);
        assert_eq!(wait.now_or_never(), Some(true));
    }

    #[tokio::test]
    async fn changing_the_transport_position_revokes_an_approval() {
        let barrier = Arc::<CaptureGate>::default();
        let _image = barrier.arm(NonZeroU32::MIN, Release::Immediately);
        let position = FramePosition::default();
        barrier.publish(Some(position));
        assert!(barrier.wait_and_approve(position, NonZeroU32::MIN).await);

        barrier.publish(None);
        barrier.publish(Some(position));
        assert!(barrier.take_approval(position).is_none());

        assert!(barrier.wait_and_approve(position, NonZeroU32::MIN).await);
        assert!(barrier.take_approval(position).is_some());
        assert!(barrier.take_approval(position).is_none());
    }
}
