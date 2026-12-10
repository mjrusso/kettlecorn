use crate::engine::expiration;
use crate::engine::snapshot::gate::{Attempt, CaptureGate, FramePosition, Release};
use crate::protocol::{self, Event};
use crate::{Error, Value};
use anyhow::{Context, Result, anyhow, bail};
use futures_util::{FutureExt, StreamExt, pin_mut, stream};
use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::num::NonZeroU32;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;
use tokio::io::{self, AsyncRead, AsyncReadExt, AsyncWriteExt, BufReader, DuplexStream, WriteHalf};
use tokio::sync::{
    OwnedRwLockReadGuard, OwnedRwLockWriteGuard, OwnedSemaphorePermit, RwLock, Semaphore,
    broadcast, mpsc, oneshot,
};
use tokio::task::{AbortHandle, JoinSet};
use tokio::time::{Instant, timeout, timeout_at};

use super::HostFunction;

const REQUEST_BYTES: usize = 2 * (protocol::MAX_FRAME_BYTES + 4);
const REJECTIONS: usize = 8;
const EVENT_HISTORY: usize = 16;
const MAX_DRAIN_BYTES: usize = 64 * 1024 * 1024;
const MAX_SERVE_BATCH: usize = 16;

type Reply = oneshot::Sender<Result<Value, Error>>;
pub(super) type Response = oneshot::Receiver<Result<Value, Error>>;

pub(super) struct Client {
    submit: mpsc::UnboundedSender<Request>,
    bytes: Arc<Semaphore>,
    active: Arc<Semaphore>,
    last_id: AtomicU32,
    events: broadcast::WeakSender<Value>,
    checkpoint: Option<CheckpointAdmission>,
}

struct CheckpointAdmission {
    gate: Arc<CaptureGate>,
    ingress: Arc<RwLock<()>>,
}

pub(super) struct Inbox {
    requests: mpsc::UnboundedReceiver<Request>,
    events: broadcast::Sender<Value>,
    pub(super) capture_gate: Option<Arc<CaptureGate>>,
}

struct SnapshotTransport {
    gate: Option<Arc<CaptureGate>>,
    position: FramePosition,
}

impl SnapshotTransport {
    fn publish_when_idle(&self, idle: impl FnOnce() -> bool) {
        if let Some(gate) = &self.gate {
            gate.publish(idle().then_some(self.position));
        }
    }

    fn received(&mut self, bytes: u64) {
        if self.gate.is_some() {
            self.position.from_guest = self.position.from_guest.saturating_add(bytes);
        }
    }

    fn sent(&mut self, bytes: usize) {
        if self.gate.is_some() {
            self.position.to_guest = self.position.to_guest.saturating_add(bytes as u64);
        }
    }

    fn disable(&mut self) {
        if let Some(gate) = self.gate.take() {
            gate.disable();
        }
    }
}

impl Drop for SnapshotTransport {
    fn drop(&mut self) {
        self.disable();
    }
}

struct Request {
    id: u32,
    frame: Frame,
    pending: Pending,
}

struct RequestSlot {
    id: NonZeroU32,
    active: OwnedSemaphorePermit,
    capacity: OwnedSemaphorePermit,
}

struct Frame {
    bytes: Vec<u8>,
    _permit: OwnedSemaphorePermit,
}

enum Outgoing {
    Request(Request),
    HostReply(Frame),
}

struct Writing {
    outgoing: Outgoing,
    deadline: Instant,
    offset: usize,
}

impl Writing {
    fn remaining(&self) -> &[u8] {
        let frame = match &self.outgoing {
            Outgoing::Request(request) => &request.frame,
            Outgoing::HostReply(frame) => frame,
        };
        &frame.bytes[self.offset..]
    }
}

enum RequestKind {
    Call {
        admission: Option<OwnedRwLockReadGuard<()>>,
    },
    Cast {
        _admission: Option<OwnedRwLockReadGuard<()>>,
    },
    Checkpoint {
        _admission: OwnedRwLockWriteGuard<()>,
    },
}

impl RequestKind {
    fn tracks_settlement(&self) -> bool {
        matches!(self, Self::Call { admission: Some(_) })
    }
}

struct Pending {
    reply: Option<Reply>,
    deadline: Instant,
    guest_budget: Duration,
    kind: RequestKind,
    _active: OwnedSemaphorePermit,
}

impl Client {
    pub(super) fn new(
        capacity: usize,
        events: Option<broadcast::Sender<Value>>,
        last_id: u32,
        capture_gate: Option<Arc<CaptureGate>>,
    ) -> (Self, Inbox) {
        let (submit, requests) = mpsc::unbounded_channel();
        let events = events.unwrap_or_else(|| broadcast::channel(EVENT_HISTORY).0);
        (
            Self {
                submit,
                bytes: Arc::new(Semaphore::new(REQUEST_BYTES)),
                active: Arc::new(Semaphore::new(capacity)),
                last_id: AtomicU32::new(last_id),
                events: events.downgrade(),
                checkpoint: capture_gate.as_ref().map(|gate| CheckpointAdmission {
                    gate: gate.clone(),
                    ingress: Arc::default(),
                }),
            },
            Inbox {
                requests,
                events,
                capture_gate,
            },
        )
    }

    pub(super) fn subscribe(&self) -> broadcast::Receiver<Value> {
        self.events
            .upgrade()
            .map(|events| events.subscribe())
            .unwrap_or_else(|| broadcast::channel(1).1)
    }

    pub(super) async fn request(
        &self,
        deadline: Instant,
        guest_budget: Duration,
        cast: bool,
        encode: impl FnOnce(u32) -> Result<Vec<u8>>,
    ) -> Result<Value, Error> {
        let admission = self
            .checkpoint
            .as_ref()
            .map(|checkpoint| {
                checkpoint
                    .ingress
                    .clone()
                    .try_read_owned()
                    .map_err(|_| Error::CheckpointInProgress)
            })
            .transpose()?;
        let kind = if cast {
            RequestKind::Cast {
                _admission: admission,
            }
        } else {
            RequestKind::Call { admission }
        };
        let slot = self.reserve_request(deadline).await?;
        let frame = encode(slot.id.get()).map_err(Error::InvalidRequest)?;
        let response = self.submit_request(slot, frame, deadline, guest_budget, kind)?;
        timeout_at(deadline, response)
            .await
            .map_err(|_| Error::Deadline)?
            .map_err(|_| Error::Stopped)?
    }

    pub(super) async fn checkpoint(
        &self,
        deadline: Instant,
        release: Release<oneshot::Receiver<()>>,
    ) -> Result<(Attempt, Response), Error> {
        let checkpoint = self.checkpoint.as_ref().ok_or_else(|| {
            Error::Checkpoint(anyhow!("VM did not start with live checkpoint support"))
        })?;
        // Requests hold read guards on `ingress`; a checkpoint takes the write guard.
        // If no other checkpoint holds or waits for it now, a timeout means pending
        // requests did not settle. A checkpoint that queues for it between this
        // check and `write_owned` also makes this one time out as `RequestsUnsettled`.
        let draining = checkpoint.ingress.try_read().is_ok();
        let admission = timeout_at(deadline, checkpoint.ingress.clone().write_owned())
            .await
            .map_err(|_| {
                if draining {
                    Error::RequestsUnsettled
                } else {
                    Error::Deadline
                }
            })?;
        let slot = self.reserve_request(deadline).await?;
        let frame = protocol::checkpoint_call(slot.id.get()).map_err(Error::InvalidRequest)?;
        let attempt = checkpoint.gate.arm(slot.id, release);
        let response = self.submit_request(
            slot,
            frame,
            deadline,
            Duration::ZERO,
            RequestKind::Checkpoint {
                _admission: admission,
            },
        )?;
        Ok((attempt, response))
    }

    async fn reserve_request(&self, deadline: Instant) -> Result<RequestSlot, Error> {
        if self.submit.is_closed() {
            return Err(Error::Stopped);
        }
        timeout_at(deadline, async {
            let active = self
                .active
                .clone()
                .acquire_owned()
                .await
                .map_err(|_| Error::Stopped)?;
            // Reserve enough for encoding before allocating a packet, then return the unused bytes.
            let capacity = self
                .bytes
                .clone()
                .acquire_many_owned((protocol::MAX_FRAME_BYTES + 4) as u32)
                .await
                .map_err(|_| Error::Stopped)?;
            Ok(RequestSlot {
                id: self.next_id()?,
                active,
                capacity,
            })
        })
        .await
        .map_err(|_| Error::Backpressure)?
    }

    fn submit_request(
        &self,
        slot: RequestSlot,
        bytes: Vec<u8>,
        deadline: Instant,
        guest_budget: Duration,
        kind: RequestKind,
    ) -> Result<Response, Error> {
        let RequestSlot {
            id,
            active,
            mut capacity,
        } = slot;
        let used = capacity
            .split(bytes.len())
            .expect("frame encoder enforces byte limit");
        drop(capacity);
        let (reply, response) = oneshot::channel();
        self.submit
            .send(Request {
                id: id.get(),
                frame: Frame {
                    bytes,
                    _permit: used,
                },
                pending: Pending {
                    reply: Some(reply),
                    deadline,
                    guest_budget,
                    kind,
                    _active: active,
                },
            })
            .map_err(|_| Error::Stopped)?;
        Ok(response)
    }

    fn next_id(&self) -> Result<NonZeroU32, Error> {
        self.last_id
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |last| {
                last.checked_add(1)
            })
            .map(|last| NonZeroU32::new(last + 1).expect("request ID increment succeeded"))
            .map_err(|_| Error::RequestIdsExhausted)
    }

    pub(super) fn close(&self) {
        self.active.close();
        self.bytes.close();
    }
}

pub(super) struct Callbacks {
    pub functions: HashMap<String, HostFunction>,
    pub deadline: Duration,
    pub capacity: usize,
}

#[derive(Default)]
pub(super) struct Output {
    pub stdout: Option<mpsc::Sender<Vec<u8>>>,
    pub stderr: Option<mpsc::Sender<Vec<u8>>>,
    pub late_loads: Option<mpsc::Sender<String>>,
}

impl Output {
    fn diagnostic(&self, message: fmt::Arguments<'_>) {
        if let Some(stderr) = &self.stderr
            && let Ok(slot) = stderr.try_reserve()
        {
            slot.send(format!("kettlecorn: {message}\n").into_bytes());
        }
    }
}

#[derive(Default)]
struct PendingWrites {
    normal: VecDeque<Request>,
    priority: VecDeque<Frame>,
    current: Option<Writing>,
}

impl PendingWrites {
    fn is_empty(&self) -> bool {
        self.normal.is_empty() && self.priority.is_empty() && self.current.is_none()
    }
}

fn idle_for_checkpoint(
    guest_running: bool,
    inbox: &Inbox,
    writes: &PendingWrites,
    pending: &HashMap<u32, Pending>,
    callbacks_idle: bool,
) -> bool {
    guest_running
        && inbox.requests.is_empty()
        && writes.is_empty()
        && callbacks_idle
        // The guest replies to the checkpoint call after its workers resume.
        && pending.values().all(|request| matches!(request.kind, RequestKind::Checkpoint { .. }))
}

pub(super) async fn run(
    peer: DuplexStream,
    mut inbox: Inbox,
    ready: oneshot::Sender<()>,
    callbacks: Callbacks,
    write_timeout: Duration,
    output: Output,
    mut exited: oneshot::Receiver<()>,
) -> Result<()> {
    let (reader, mut writer) = tokio::io::split(peer);
    // The stream must keep a partial frame when another select branch wins.
    let frames = stream::unfold(BufReader::new(reader), |mut reader| async move {
        let frame = read_frame(&mut reader).await;
        Some((frame, reader))
    });
    pin_mut!(frames);
    let mut ready = Some(ready);
    let mut writes = PendingWrites::default();
    let mut pending: HashMap<u32, Pending> = HashMap::new();
    let mut calls = JoinSet::<(Vec<u8>, super::HostResult, OwnedSemaphorePermit)>::new();
    // Running callbacks by reply token, so a cancel notice can abort one. A
    // result is sent only while its task is still the token's entry.
    let mut running: HashMap<Vec<u8>, AbortHandle> = HashMap::new();
    let host_slots = Arc::new(Semaphore::new(callbacks.capacity));
    let rejection_slots = Arc::new(Semaphore::new(REJECTIONS));
    let mut reported_decode_error = false;
    let mut reported_oversize = false;
    let mut reported_overload = false;
    let mut served = 0;
    // After the guest exits, only its buffered output remains to read.
    let mut exiting = false;
    let mut snapshot = SnapshotTransport {
        gate: inbox.capture_gate.take(),
        position: FramePosition::default(),
    };

    loop {
        snapshot.publish_when_idle(|| {
            idle_for_checkpoint(
                !exiting && ready.is_none(),
                &inbox,
                &writes,
                &pending,
                running.is_empty() && calls.is_empty(),
            )
        });
        if served == MAX_SERVE_BATCH {
            tokio::task::yield_now().await;
            served = 0;
        }
        served += 1;

        if guest_exited(&mut exiting, &mut exited) {
            writes.current = None;
            // Their replies could not reach the guest.
            calls.abort_all();
        } else if writes.current.is_none() {
            writes.current = next_write(&mut writes.normal, &mut writes.priority, write_timeout)?;
        }
        let write_deadline = writes.current.as_ref().map(|frame| frame.deadline);
        if write_deadline.is_some_and(|deadline| deadline <= Instant::now()) {
            let frame = writes.current.take().unwrap();
            // Subsequent bytes would be interpreted as part of the incomplete frame.
            anyhow::ensure!(
                frame.offset == 0,
                "write deadline exceeded after a partial guest frame"
            );
            match frame.outgoing {
                Outgoing::Request(request) => {
                    request.pending.respond(Err(Error::Deadline));
                    continue;
                }
                Outgoing::HostReply(_) => {
                    bail!("guest stopped reading before accepting a host reply")
                }
            }
        }

        // Try a newly queued reply before yielding to the guest. When the pipe is
        // backpressured, the select still services reads and independent deadlines.
        let written = write_chunk(&mut writer, writes.current.as_mut()).now_or_never();
        let written = if written.is_some() {
            written
        } else {
            let deadline = pending.values().filter_map(Pending::reply_deadline).min();
            tokio::select! {
                count = write_chunk(&mut writer, writes.current.as_mut()) => Some(count),
                _ = expiration(write_deadline) => None,
                _ = expiration(deadline) => {
                    let now = Instant::now();
                    for request in pending.values_mut() {
                        if request.kind.tracks_settlement() && request.reply_expired(now) {
                            request.timeout_caller();
                        }
                    }
                    for (_, request) in pending.extract_if(|_, request| request.reply_expired(now)) {
                        request.respond(Err(Error::Deadline));
                    }
                    None
                }
                _ = &mut exited, if !exiting => {
                    exiting = true;
                    None
                }
                request = inbox.requests.recv(), if !exiting => {
                    let Some(request) = request else { return Ok(()); };
                    if !request.pending.caller_gone() {
                        writes.normal.push_back(request);
                    }
                    None
                }
                Some(completed) = calls.join_next_with_id(), if !exiting => {
                    match completed {
                        Ok((id, (token, result, slot))) => {
                            // Otherwise the call was cancelled after it finished.
                            if running.get(&token).is_some_and(|handle| handle.id() == id) {
                                running.remove(&token);
                                send_host_reply(&mut writes.priority, &token, result, slot)?;
                            }
                        }
                        // Aborted by a cancel notice; dropping the call released its slot.
                        Err(error) if error.is_cancelled() => {}
                        Err(error) => return Err(error).context("join host callback"),
                    }
                    None
                }
                Some(frame) = frames.next() => {
                    let (bytes, frame) = match frame {
                        Err(_) if guest_exited(&mut exiting, &mut exited) => return Ok(()),
                        frame => frame.context("read guest frame")?,
                    };
                    let Some(frame) = frame else {
                        snapshot.disable();
                        if !reported_oversize {
                            output.diagnostic(format_args!("discarded oversized guest frame"));
                            reported_oversize = true;
                        }
                        continue;
                    };
                    snapshot.received(bytes);
                    match protocol::event(&frame)? {
                        // These need a running guest.
                        Some(Event::Ready(_) | Event::HostCall { .. } | Event::RejectedHostCall(_))
                            if guest_exited(&mut exiting, &mut exited) => {}
                        Some(Event::Ready(version)) => {
                            anyhow::ensure!(
                                version == Some(protocol::EMBEDDED_API),
                                "runtime guest does not support embedded API version {} (advertised {version:?})",
                                protocol::EMBEDDED_API
                            );
                            if let Some(ready) = ready.take() {
                                let _ = ready.send(());
                            }
                        }
                        Some(Event::BootFailed) => bail!("guest applications failed to boot"),
                        Some(Event::LateLoad(module)) => match &output.late_loads {
                            Some(sender) => {
                                let _ = sender.try_send(module);
                            }
                            None => output.diagnostic(format_args!("{module} was loaded after preload")),
                        },
                        Some(Event::Undecodable(error)) => {
                            snapshot.disable();
                            if !reported_decode_error {
                                output.diagnostic(format_args!("could not decode guest message: {error}"));
                                reported_decode_error = true;
                            }
                        }
                        None => snapshot.disable(),
                        Some(Event::GuestMessage(value)) => {
                            let _ = inbox.events.send(value);
                        }
                        Some(Event::Output { stderr, bytes }) => {
                            let sender = if stderr { &output.stderr } else { &output.stdout };
                            if let Some(sender) = sender
                                && let Ok(slot) = sender.try_reserve()
                            {
                                slot.send(bytes.to_vec());
                            }
                        }
                        Some(Event::SendResult { id, status }) => {
                            if status != 0 {
                                finish(&mut pending, id, Err(Error::Protocol(anyhow!("guest rejected send (status {status})"))));
                            } else if pending.get(&id).is_some_and(|request| matches!(request.kind, RequestKind::Cast { .. })) {
                                finish(&mut pending, id, Ok(Value::atom("ok")));
                            }
                        }
                        Some(Event::Reply { id, result }) => {
                            finish(&mut pending, id, result.map_err(Error::Protocol));
                        }
                        Some(Event::ProxyTimeout(id)) => {
                            if let Some(request) = pending.get_mut(&id)
                                && request.kind.tracks_settlement()
                            {
                                request.timeout_caller();
                            }
                        }
                        // Tokens come from the guest; a second call with a live
                        // token is dropped, accepted or not, since a reply would
                        // reach the first call's caller.
                        Some(Event::HostCall { token, .. } | Event::RejectedHostCall(token))
                            if running.contains_key(&token) => {}
                        Some(Event::HostCall { name, args, token }) => {
                            if let Ok(slot) = host_slots.clone().try_acquire_owned() {
                                let Some(function) = callbacks.functions.get(&name).cloned() else {
                                    send_host_reply(&mut writes.priority, &token, Err(protocol::NO_HOST_HANDLER.into()), slot)?;
                                    continue;
                                };
                                let started = Instant::now();
                                let mut call = Box::pin(
                                    AssertUnwindSafe(async move { function(args).await })
                                        .catch_unwind()
                                        .map(|result| result.unwrap_or_else(|_| Err("host function panicked".into())))
                                );
                                if let Some(result) = call.as_mut().now_or_never() {
                                    send_host_reply(&mut writes.priority, &token, result, slot)?;
                                } else {
                                    let waiting = timeout(callbacks.deadline.saturating_sub(started.elapsed()), call);
                                    let key = token.clone();
                                    let handle = calls.spawn(async move {
                                        let result = waiting.await
                                            .unwrap_or_else(|_| Err("host function deadline exceeded".into()));
                                        (token, result, slot)
                                    });
                                    running.insert(key, handle);
                                }
                            } else {
                                reject_host_call(&mut writes.priority, &rejection_slots, &token, "host call capacity exhausted", &output, &mut reported_overload)?;
                            }
                        }
                        Some(Event::RejectedHostCall(token)) => {
                            reject_host_call(&mut writes.priority, &rejection_slots, &token, "invalid or oversized host call arguments", &output, &mut reported_overload)?;
                        }
                        Some(Event::HostCallCancel(token)) => {
                            if let Some(handle) = running.remove(&token) {
                                handle.abort();
                            }
                        }
                    }
                    None
                }
            }
        };

        if let Some(written) = written {
            let frame = writes.current.as_mut().unwrap();
            if written.is_err() && guest_exited(&mut exiting, &mut exited) {
                continue;
            }
            let count = written?;
            snapshot.sent(count);
            if count == 0 {
                writes.current = None;
                continue;
            }
            frame.offset += count;
            if frame.remaining().is_empty() {
                let frame = writes.current.take().unwrap();
                if let Outgoing::Request(Request {
                    id,
                    pending: mut request,
                    ..
                }) = frame.outgoing
                {
                    request.deadline = request.deadline.max(Instant::now() + request.guest_budget);
                    pending.insert(id, request);
                }
            }
        }
    }
}

impl Pending {
    fn caller_gone(&self) -> bool {
        self.reply.as_ref().is_none_or(Reply::is_closed)
    }

    fn reply_deadline(&self) -> Option<Instant> {
        // A parked checkpoint holds its reply until the source is released.
        (self.reply.is_some() && !matches!(self.kind, RequestKind::Checkpoint { .. }))
            .then_some(self.deadline)
    }

    fn reply_expired(&self, now: Instant) -> bool {
        self.reply_deadline()
            .is_some_and(|deadline| deadline <= now)
    }

    fn timeout_caller(&mut self) {
        if let Some(reply) = self.reply.take() {
            let _ = reply.send(Err(Error::Deadline));
        }
    }

    fn respond(self, result: Result<Value, Error>) {
        let Self { reply, kind, .. } = self;
        // Drop `kind`, which holds the request's admission, before replying so the
        // caller can submit another request as soon as it receives the reply.
        drop(kind);
        if let Some(reply) = reply {
            let _ = reply.send(result);
        }
    }
}

fn next_write(
    normal: &mut VecDeque<Request>,
    priority: &mut VecDeque<Frame>,
    write_timeout: Duration,
) -> Result<Option<Writing>> {
    let now = Instant::now();
    let limit = now
        .checked_add(write_timeout)
        .context("frame write deadline exceeds the clock range")?;
    if let Some(frame) = priority.pop_front() {
        return Ok(Some(Writing {
            outgoing: Outgoing::HostReply(frame),
            deadline: limit,
            offset: 0,
        }));
    }
    while let Some(request) = normal.pop_front() {
        if request.pending.caller_gone() {
            continue;
        }
        if request.pending.deadline <= now {
            request.pending.respond(Err(Error::Deadline));
            continue;
        }
        return Ok(Some(Writing {
            deadline: limit.min(request.pending.deadline),
            outgoing: Outgoing::Request(request),
            offset: 0,
        }));
    }
    Ok(None)
}

async fn write_chunk(
    writer: &mut WriteHalf<DuplexStream>,
    frame: Option<&mut Writing>,
) -> Result<usize> {
    let Some(frame) = frame else {
        return std::future::pending().await;
    };
    let count = if let Outgoing::Request(request) = &mut frame.outgoing
        && frame.offset == 0
    {
        let Some(reply) = &mut request.pending.reply else {
            return Ok(0);
        };
        tokio::select! {
            biased;
            _ = reply.closed() => return Ok(0),
            count = writer.write(&request.frame.bytes) => count,
        }
    } else {
        writer.write(frame.remaining()).await
    }
    .context("write guest frame")?;
    anyhow::ensure!(count != 0, "guest writer closed");
    Ok(count)
}

async fn read_frame(reader: &mut (impl AsyncRead + Unpin)) -> Result<(u64, Option<Vec<u8>>)> {
    let len = read_frame_length(reader).await?;
    check_frame_drain_limit(len)?;
    let tag = reader.read_u8().await.context("read guest frame tag")?;
    let frame = read_frame_body(reader, len - 1, tag).await?;
    Ok((u64::from(len) + 4, frame))
}

pub(crate) async fn read_frame_length(reader: &mut (impl AsyncRead + Unpin)) -> Result<u32> {
    let len = reader.read_u32().await.context("read guest frame length")?;
    anyhow::ensure!(len != 0, "empty guest frame");
    Ok(len)
}

pub(crate) fn check_frame_drain_limit(len: u32) -> Result<()> {
    anyhow::ensure!(
        len as usize <= MAX_DRAIN_BYTES,
        "guest frame exceeds drain limit: {len} bytes"
    );
    Ok(())
}

pub(crate) async fn read_frame_body(
    reader: &mut (impl AsyncRead + Unpin),
    payload_len: u32,
    tag: u8,
) -> Result<Option<Vec<u8>>> {
    let len = payload_len as usize + 1;
    if len <= protocol::MAX_FRAME_BYTES {
        let mut frame = vec![0; len];
        frame[0] = tag;
        reader
            .read_exact(&mut frame[1..])
            .await
            .context("read guest frame body")?;
        return Ok(Some(frame));
    }
    let payload_len = u64::from(payload_len);
    let drained = io::copy(&mut reader.take(payload_len), &mut io::sink()).await?;
    anyhow::ensure!(drained == payload_len, "truncated oversized guest frame");
    Ok(None)
}

// Records an exit signalled while another branch was ready.
fn guest_exited(exiting: &mut bool, exited: &mut oneshot::Receiver<()>) -> bool {
    *exiting = *exiting || exited.try_recv().is_ok();
    *exiting
}

fn finish(pending: &mut HashMap<u32, Pending>, id: u32, result: Result<Value, Error>) {
    if let Some(request) = pending.remove(&id) {
        request.respond(result);
    }
}

fn send_host_reply(
    priority: &mut VecDeque<Frame>,
    token: &[u8],
    result: Result<Value, String>,
    slot: OwnedSemaphorePermit,
) -> Result<()> {
    let bytes = protocol::reply(token, result).or_else(|_| {
        protocol::reply(
            token,
            Err("host function result exceeds protocol limits".into()),
        )
    })?;
    priority.push_back(Frame {
        bytes,
        _permit: slot,
    });
    Ok(())
}

fn reject_host_call(
    priority: &mut VecDeque<Frame>,
    slots: &Arc<Semaphore>,
    token: &[u8],
    reason: &str,
    output: &Output,
    reported_overload: &mut bool,
) -> Result<()> {
    if let Ok(slot) = slots.clone().try_acquire_owned() {
        send_host_reply(priority, token, Err(reason.into()), slot)?;
    } else if !*reported_overload {
        output.diagnostic(format_args!("guest host-call rejection queue full"));
        *reported_overload = true;
    }
    Ok(())
}

#[cfg(test)]
mod tests;
