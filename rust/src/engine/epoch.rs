use std::future::{Future, poll_fn};
use std::pin::pin;
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};
use std::thread::{self, Thread};
use std::time::Duration;
use wasmtime::Engine;

#[derive(Default)]
struct EpochState {
    polls: AtomicUsize,
    stopped: AtomicBool,
}

pub(super) struct EpochClock {
    state: Arc<EpochState>,
    thread: Thread,
}

struct EpochPoll<'a>(&'a EpochClock);

impl<'a> EpochPoll<'a> {
    fn new(clock: &'a EpochClock) -> Self {
        if clock.state.polls.fetch_add(1, Ordering::Relaxed) == 0 {
            clock.thread.unpark();
        }
        Self(clock)
    }
}

impl Drop for EpochPoll<'_> {
    fn drop(&mut self) {
        self.0.state.polls.fetch_sub(1, Ordering::Relaxed);
    }
}

impl EpochClock {
    pub(super) fn start(engine: Engine) -> Self {
        let state = Arc::new(EpochState::default());
        let shared = state.clone();
        let ticker = thread::spawn(move || {
            while !shared.stopped.load(Ordering::Relaxed) {
                if shared.polls.load(Ordering::Relaxed) == 0 {
                    thread::park();
                    continue;
                }
                thread::sleep(Duration::from_millis(10));
                if shared.polls.load(Ordering::Relaxed) > 0 {
                    engine.increment_epoch();
                }
            }
        });
        Self {
            state,
            thread: ticker.thread().clone(),
        }
    }

    pub(super) async fn drive<F: Future>(&self, future: F) -> F::Output {
        let mut future = pin!(future);
        poll_fn(|cx| {
            let _active = EpochPoll::new(self);
            future.as_mut().poll(cx)
        })
        .await
    }
}

impl Drop for EpochClock {
    fn drop(&mut self) {
        self.state.stopped.store(true, Ordering::Relaxed);
        self.thread.unpark();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::engine;
    use wasmtime::{Instance, Module, Store, Trap};

    #[tokio::test]
    async fn epoch_clock_interrupts_a_busy_poll_after_idle() {
        let engine = engine(true).unwrap();
        let clock = EpochClock::start(engine.clone());
        // (module (func (export "run") (loop br 0)))
        let module = Module::from_binary(
            &engine,
            b"\0asm\x01\0\0\0\x01\x04\x01\x60\0\0\x03\x02\x01\0\x07\x07\x01\x03run\0\0\x0a\x09\x01\x07\0\x03\x40\x0c\0\x0b\x0b",
        )
        .unwrap();
        let mut store = Store::new(&engine, ());
        // Fuel bounds the loop if the clock never interrupts it.
        store.set_fuel(2_000_000_000).unwrap();
        let instance = Instance::new(&mut store, &module, &[]).unwrap();
        let run = instance
            .get_typed_func::<(), ()>(&mut store, "run")
            .unwrap();

        let error = clock
            .drive(async {
                tokio::time::sleep(Duration::from_millis(200)).await;
                store.set_epoch_deadline(1);
                run.call(&mut store, ())
            })
            .await
            .unwrap_err();
        assert_eq!(error.downcast_ref::<Trap>(), Some(&Trap::Interrupt));
    }
}
