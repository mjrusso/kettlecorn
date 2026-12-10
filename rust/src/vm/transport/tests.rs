use super::*;
use crate::engine::snapshot::gate::Release;
use std::sync::atomic::{AtomicUsize, Ordering};

#[tokio::test]
async fn closing_the_snapshot_transport_ends_a_live_preflight_wait() {
    let gate = Arc::<CaptureGate>::default();
    let _image = gate.arm(NonZeroU32::MIN, Release::Immediately);
    let position = FramePosition::default();
    let transport = SnapshotTransport {
        gate: Some(gate.clone()),
        position,
    };
    let mut wait = std::pin::pin!(gate.wait_and_approve(position, NonZeroU32::MIN));
    assert!(futures_util::poll!(&mut wait).is_pending());

    drop(transport);
    assert!(matches!(
        futures_util::poll!(&mut wait),
        std::task::Poll::Ready(false)
    ));
}

#[tokio::test]
async fn checkpoint_admission_drains_requests_and_waits_for_guest_settlement() {
    let (mut guest, peer) = tokio::io::duplex(64);
    let (client, inbox) = Client::new(1, None, 0, Some(Arc::default()));
    let (ready, _boot) = oneshot::channel();
    let (_exit, exited) = oneshot::channel();
    let session = tokio::spawn(run(
        peer,
        inbox,
        ready,
        Callbacks {
            functions: HashMap::new(),
            deadline: Duration::from_secs(1),
            capacity: 1,
        },
        Duration::from_secs(5),
        Output::default(),
        exited,
    ));
    let deadline = Instant::now() + Duration::from_secs(5);
    let (attempt, response) = {
        let mut earlier =
            std::pin::pin!(client.request(deadline, Duration::ZERO, true, |_| { Ok(vec![6; 4]) }));
        assert!(futures_util::poll!(&mut earlier).is_pending());
        let mut previous_frame = [0; 4];
        timeout_at(deadline, guest.read_exact(&mut previous_frame))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(previous_frame, [6; 4]);

        let mut checkpoint = std::pin::pin!(client.checkpoint(deadline, Release::Immediately));
        assert!(futures_util::poll!(&mut checkpoint).is_pending());
        assert!(matches!(
            client
                .request(deadline, Duration::ZERO, true, |_| unreachable!())
                .await,
            Err(Error::CheckpointInProgress)
        ));
        acknowledge(&mut guest, 1_u32.to_be_bytes()).await;
        earlier.await.unwrap();

        checkpoint.await.unwrap()
    };
    let expected = protocol::checkpoint_call(attempt.id.get()).unwrap();
    let mut written = vec![0; expected.len()];
    timeout_at(deadline, guest.read_exact(&mut written))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(written, expected);
    drop(attempt);
    drop(response);
    assert!(matches!(
        client
            .request(deadline, Duration::ZERO, true, |_| unreachable!())
            .await,
        Err(Error::CheckpointInProgress)
    ));

    let settled = protocol::message_frame(vec![
        (Value::atom("type"), Value::atom("kettlecorn")),
        (Value::atom("event"), Value::atom("proxy_reply")),
        (Value::atom("id"), Value::from(2)),
        (Value::atom("result"), Value::atom("available")),
    ]);
    guest.write_all(&settled).await.unwrap();
    let request = async {
        loop {
            match client
                .request(deadline, Duration::ZERO, true, |_| Ok(vec![7; 4]))
                .await
            {
                Err(Error::CheckpointInProgress) => tokio::task::yield_now().await,
                result => break result.unwrap(),
            }
        }
    };
    let acknowledge_request = async {
        let mut written = [0; 4];
        guest.read_exact(&mut written).await.unwrap();
        assert_eq!(written, [7; 4]);
        acknowledge(&mut guest, 3_u32.to_be_bytes()).await;
    };
    timeout_at(deadline, async {
        tokio::join!(request, acknowledge_request)
    })
    .await
    .unwrap();
    drop(client);
    session.await.unwrap().unwrap();
}

#[tokio::test]
async fn cancellation_discards_a_selected_frame_before_its_first_byte() {
    let (mut guest, mut peer) = tokio::io::duplex(64);
    peer.write_all(&[9; 64]).await.unwrap();
    let (client, inbox) = Client::new(16, None, 0, None);
    let (ready, _boot) = oneshot::channel();
    let (_exit, exited) = oneshot::channel();
    let session = run(
        peer,
        inbox,
        ready,
        Callbacks {
            functions: HashMap::new(),
            deadline: Duration::from_secs(1),
            capacity: 4,
        },
        Duration::from_secs(5),
        Output::default(),
        exited,
    );
    pin_mut!(session);
    let request = client.request(
        Instant::now() + Duration::from_secs(5),
        Duration::ZERO,
        true,
        |_| Ok(vec![7; 4]),
    );
    let mut request = Box::pin(request);
    assert!(request.as_mut().now_or_never().is_none());
    assert!(session.as_mut().now_or_never().is_none());
    drop(request);
    assert!(session.as_mut().now_or_never().is_none());
    let mut filler = [0; 64];
    guest.read_exact(&mut filler).await.unwrap();
    assert_eq!(filler, [9; 64]);
    assert!(session.as_mut().now_or_never().is_none());
    let mut unwanted = [0; 4];
    assert!(guest.read(&mut unwanted).now_or_never().is_none());
}

#[tokio::test]
async fn a_boot_reply_without_the_embedded_api_does_not_open_a_session() {
    let (mut guest, peer) = tokio::io::duplex(128);
    let (_client, inbox) = Client::new(16, None, 0, None);
    let (ready, boot) = oneshot::channel();
    let (_exit, exited) = oneshot::channel();
    guest
        .write_all(&protocol::message_frame(vec![
            (Value::atom("type"), Value::atom("kettlecorn")),
            (Value::atom("event"), Value::atom("boot_ready")),
        ]))
        .await
        .unwrap();
    let result = run(
        peer,
        inbox,
        ready,
        Callbacks {
            functions: HashMap::new(),
            deadline: Duration::from_secs(1),
            capacity: 4,
        },
        Duration::from_secs(5),
        Output::default(),
        exited,
    )
    .now_or_never()
    .expect("the old boot reply must fail immediately");
    assert!(
        result
            .unwrap_err()
            .to_string()
            .contains("embedded API version")
    );
    assert!(boot.await.is_err());
}

#[tokio::test]
async fn writer_runs_before_reader_drains_a_backlog() {
    const BACKLOG: usize = 64;
    let frame = protocol::host_call_frame("ping", 0);
    let (mut guest, peer) = tokio::io::duplex(frame.len() * BACKLOG);
    guest.write_all(&frame.repeat(BACKLOG)).await.unwrap();

    let (_client, inbox) = Client::new(16, None, 0, None);
    let (ready, _boot) = oneshot::channel();
    let (_exit, exited) = oneshot::channel();
    let served = Arc::new(AtomicUsize::new(0));
    let calls = served.clone();
    let callback: HostFunction = Arc::new(move |_| {
        calls.fetch_add(1, Ordering::Relaxed);
        Box::pin(async { Ok(Value::atom("ok")) })
    });
    let session = run(
        peer,
        inbox,
        ready,
        Callbacks {
            functions: HashMap::from([("ping".into(), callback)]),
            deadline: Duration::from_secs(1),
            capacity: BACKLOG,
        },
        Duration::from_secs(5),
        Output::default(),
        exited,
    );
    pin_mut!(session);
    assert!(session.as_mut().now_or_never().is_none());

    let count = served.load(Ordering::Relaxed);
    assert!(
        count < BACKLOG,
        "reader drained the backlog before yielding"
    );
    let reply = read_frame(&mut guest)
        .now_or_never()
        .unwrap()
        .unwrap()
        .1
        .unwrap();
    let expected = protocol::reply(&[0], Ok(Value::atom("ok"))).unwrap();
    assert_eq!(reply, expected[4..]);
}

#[test]
fn request_ids_stop_at_exhaustion() {
    let (client, _inbox) = Client::new(3, None, 0, None);
    assert_eq!(client.next_id().unwrap().get(), 1);
    client.last_id.store(u32::MAX - 1, Ordering::Relaxed);
    assert_eq!(client.next_id().unwrap().get(), u32::MAX);
    assert!(matches!(client.next_id(), Err(Error::RequestIdsExhausted)));
    assert!(matches!(client.next_id(), Err(Error::RequestIdsExhausted)));
}

#[tokio::test]
async fn rejects_truncated_frames_and_lengths_above_the_drain_limit() {
    let mut oversized = ((protocol::MAX_FRAME_BYTES + 1) as u32)
        .to_be_bytes()
        .to_vec();
    oversized.push(protocol::MESSAGE_TAG);
    let truncated = read_frame(&mut oversized.as_slice()).await.unwrap_err();
    assert_eq!(truncated.to_string(), "truncated oversized guest frame");

    let (mut guest, mut reader) = tokio::io::duplex(8);
    guest
        .write_all(&((MAX_DRAIN_BYTES + 1) as u32).to_be_bytes())
        .await
        .unwrap();
    let above_drain = timeout(Duration::from_secs(5), read_frame(&mut reader))
        .await
        .expect("reject the length while the guest stream is still open")
        .unwrap_err();
    assert!(above_drain.to_string().contains("exceeds drain limit"));
}

async fn acknowledge(guest: &mut DuplexStream, id: [u8; 4]) {
    let frame = [
        0,
        0,
        0,
        6,
        protocol::SEND_RESULT_TAG,
        id[0],
        id[1],
        id[2],
        id[3],
        0,
    ];
    guest.write_all(&frame).await.unwrap();
}

#[tokio::test]
async fn host_replies_stay_bounded_while_the_guest_stops_reading() {
    timeout(Duration::from_secs(10), async {
        let host_capacity = 6;
        let (mut guest, peer) = tokio::io::duplex(64);
        let (client, inbox) = Client::new(16, None, 0, None);
        let client = Arc::new(client);
        let (ready, _boot) = oneshot::channel();
        let (_exit, exited) = oneshot::channel();
        let callback: HostFunction =
            Arc::new(|_| Box::pin(async { Ok(Value::Binary(vec![0; 4096])) }));
        let (stderr, mut diagnostics) = mpsc::channel(1);
        let session = tokio::spawn(run(
            peer,
            inbox,
            ready,
            Callbacks {
                functions: HashMap::from([("large".into(), callback)]),
                deadline: Duration::from_secs(1),
                capacity: host_capacity,
            },
            Duration::from_secs(5),
            Output {
                stderr: Some(stderr),
                ..Output::default()
            },
            exited,
        ));

        let pending = tokio::spawn({
            let client = client.clone();
            async move {
                client
                    .request(
                        Instant::now() + Duration::from_secs(8),
                        Duration::ZERO,
                        true,
                        |id| Ok(id.to_be_bytes().to_vec()),
                    )
                    .await
            }
        });
        let mut pending_id = [0; 4];
        guest.read_exact(&mut pending_id).await.unwrap();
        guest
            .write_all(&protocol::host_call_frame("large", 0))
            .await
            .unwrap();
        let first_frame_len = guest.read_u32().await.unwrap() as usize;
        assert!(first_frame_len > 64);

        let reply_count = (host_capacity + REJECTIONS) as u8;
        for token in 1..=reply_count {
            guest
                .write_all(&protocol::host_call_frame("large", token))
                .await
                .unwrap();
        }
        acknowledge(&mut guest, pending_id).await;
        assert_eq!(pending.await.unwrap().unwrap(), Value::atom("ok"));
        let expired = client
            .request(
                Instant::now() + Duration::from_millis(50),
                Duration::ZERO,
                true,
                |id| Ok(id.to_be_bytes().to_vec()),
            )
            .await;
        assert!(matches!(expired, Err(Error::Deadline)));

        let (submitted, queued) = oneshot::channel();
        let next = tokio::spawn({
            let client = client.clone();
            async move {
                client
                    .request(
                        Instant::now() + Duration::from_secs(8),
                        Duration::ZERO,
                        true,
                        |id| {
                            submitted.send(()).unwrap();
                            Ok(id.to_be_bytes().to_vec())
                        },
                    )
                    .await
            }
        });
        queued.await.unwrap();

        let mut seen = vec![false; usize::from(reply_count)];
        let mut body = vec![0; first_frame_len];
        guest.read_exact(&mut body).await.unwrap();
        for index in 0..reply_count {
            if index > 0 {
                body = read_frame(&mut guest).await.unwrap().1.unwrap();
            }
            let token = body[10];
            assert!(!std::mem::replace(&mut seen[usize::from(token)], true));
            let expected = if usize::from(token) < host_capacity {
                Ok(Value::Binary(vec![0; 4096]))
            } else {
                Err("host call capacity exhausted".into())
            };
            let frame = protocol::reply(&[token], expected).unwrap();
            assert_eq!(body, frame[4..]);
        }

        let mut next_id = [0; 4];
        guest.read_exact(&mut next_id).await.unwrap();
        acknowledge(&mut guest, next_id).await;
        assert_eq!(next.await.unwrap().unwrap(), Value::atom("ok"));
        assert_eq!(
            diagnostics.try_recv().unwrap(),
            b"kettlecorn: guest host-call rejection queue full\n"
        );
        drop(client);
        session.await.unwrap().unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn a_full_writer_keeps_reply_dispatch_and_deadlines_running() {
    let (mut guest, peer) = tokio::io::duplex(4 * 1024);
    let (client, inbox) = Client::new(16, None, 0, None);
    let client = Arc::new(client);
    let (ready, _boot) = oneshot::channel();
    let (_exit, exited) = oneshot::channel();
    let session = tokio::spawn(run(
        peer,
        inbox,
        ready,
        Callbacks {
            functions: HashMap::new(),
            deadline: Duration::from_secs(1),
            capacity: 4,
        },
        Duration::from_millis(500),
        Output::default(),
        exited,
    ));
    let initial = tokio::spawn({
        let client = client.clone();
        async move {
            client
                .request(
                    Instant::now() + Duration::from_secs(6),
                    Duration::from_secs(1),
                    true,
                    |id| Ok(id.to_be_bytes().to_vec()),
                )
                .await
        }
    });
    let mut first_id = [0; 4];
    guest.read_exact(&mut first_id).await.unwrap();

    let (reserved, both) = oneshot::channel();
    let max_frame = protocol::MAX_FRAME_BYTES + 4;
    let blocked = tokio::spawn({
        let client = client.clone();
        async move {
            client
                .request(
                    Instant::now() + Duration::from_secs(10),
                    Duration::from_secs(1),
                    false,
                    |_| Ok(vec![1; max_frame]),
                )
                .await
        }
    });
    let mut marker = [0];
    guest.read_exact(&mut marker).await.unwrap();
    assert_eq!(marker, [1]);

    let queued = tokio::spawn({
        let client = client.clone();
        async move {
            client
                .request(
                    Instant::now() + Duration::from_secs(10),
                    Duration::from_secs(1),
                    false,
                    |_| {
                        let _ = reserved.send(());
                        Ok(vec![2; max_frame])
                    },
                )
                .await
        }
    });
    both.await.unwrap();
    let full = client
        .request(
            Instant::now() + Duration::from_millis(10),
            Duration::from_secs(1),
            false,
            |_| panic!("admission must wait for byte capacity"),
        )
        .await;
    assert!(matches!(full, Err(Error::Backpressure)));

    acknowledge(&mut guest, first_id).await;
    assert_eq!(initial.await.unwrap().unwrap(), Value::atom("ok"));
    let error = timeout(Duration::from_secs(2), session)
        .await
        .expect("a partial frame kept the session open")
        .unwrap()
        .unwrap_err();
    assert!(error.to_string().contains("partial guest frame"));
    assert!(blocked.await.unwrap().is_err());
    assert!(queued.await.unwrap().is_err());
}

#[tokio::test]
async fn after_the_guest_exits_forwards_buffered_output_and_ignores_requests_for_it() {
    let (mut guest, peer) = tokio::io::duplex(1024);
    guest
        .write_all(&protocol::message_frame(vec![
            (Value::atom("type"), Value::atom("kettlecorn")),
            (Value::atom("event"), Value::atom("boot_ready")),
            (
                Value::atom("embedded_api"),
                Value::Integer(protocol::EMBEDDED_API.into()),
            ),
        ]))
        .await
        .unwrap();
    guest
        .write_all(&protocol::host_call_frame("ping", 0))
        .await
        .unwrap();
    guest
        .write_all(&protocol::message_frame(vec![
            (Value::atom("type"), Value::atom("kettlecorn")),
            (Value::atom("event"), Value::atom("late_load")),
            (Value::atom("module"), Value::binary("kettlecorn_late")),
        ]))
        .await
        .unwrap();
    drop(guest);
    let (client, inbox) = Client::new(16, None, 0, None);
    let (ready, boot) = oneshot::channel();
    let served = Arc::new(AtomicUsize::new(0));
    let calls = served.clone();
    let callback: HostFunction = Arc::new(move |_| {
        calls.fetch_add(1, Ordering::Relaxed);
        Box::pin(async { Ok(Value::atom("ok")) })
    });
    let (exit, exited) = oneshot::channel();
    let (late_loads, mut received) = mpsc::channel(1);
    // Writing this queued request to the closed stream would fail.
    let request = tokio::spawn(async move {
        client
            .request(
                Instant::now() + Duration::from_secs(5),
                Duration::ZERO,
                true,
                |_| Ok(vec![7; 4]),
            )
            .await
    });
    tokio::task::yield_now().await;
    exit.send(()).unwrap();
    let session = tokio::spawn(run(
        peer,
        inbox,
        ready,
        Callbacks {
            functions: HashMap::from([("ping".into(), callback)]),
            deadline: Duration::from_secs(1),
            capacity: 4,
        },
        Duration::from_secs(5),
        Output {
            late_loads: Some(late_loads),
            ..Output::default()
        },
        exited,
    ));
    session.await.unwrap().unwrap();
    assert_eq!(received.try_recv().as_deref(), Ok("kettlecorn_late"));
    assert!(request.await.unwrap().is_err());
    assert!(boot.await.is_err());
    assert_eq!(served.load(Ordering::Relaxed), 0);
}

#[tokio::test]
async fn guest_exit_aborts_pending_callbacks() {
    struct Dropped(Arc<AtomicUsize>);
    impl Drop for Dropped {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }
    let (mut guest, peer) = tokio::io::duplex(1024);
    let (_client, inbox) = Client::new(16, None, 0, None);
    let (ready, _boot) = oneshot::channel();
    let (exit, exited) = oneshot::channel();
    let started = Arc::new(AtomicUsize::new(0));
    let dropped = Arc::new(AtomicUsize::new(0));
    let callback: HostFunction = {
        let (started, dropped) = (started.clone(), dropped.clone());
        Arc::new(move |_| {
            started.fetch_add(1, Ordering::Relaxed);
            let guard = Dropped(dropped.clone());
            Box::pin(async move {
                let _guard = guard;
                std::future::pending().await
            })
        })
    };
    let session = tokio::spawn(run(
        peer,
        inbox,
        ready,
        Callbacks {
            functions: HashMap::from([("wait".into(), callback)]),
            deadline: Duration::from_secs(60),
            capacity: 4,
        },
        Duration::from_secs(5),
        Output::default(),
        exited,
    ));
    guest
        .write_all(&protocol::host_call_frame("wait", 0))
        .await
        .unwrap();
    timeout(Duration::from_secs(1), async {
        while started.load(Ordering::Relaxed) == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the callback did not start");
    // The session keeps draining until the guest's output ends.
    exit.send(()).unwrap();
    timeout(Duration::from_secs(1), async {
        while dropped.load(Ordering::Relaxed) == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the callback was not aborted");
    assert!(!session.is_finished());
    drop(guest);
    session.await.unwrap().unwrap();
}

#[tokio::test]
async fn a_cancel_notice_aborts_its_callback_and_frees_its_slot() {
    struct Dropped(Arc<AtomicUsize>);
    impl Drop for Dropped {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }
    let (mut guest, peer) = tokio::io::duplex(1024);
    let (_client, inbox) = Client::new(16, None, 0, None);
    let (ready, _boot) = oneshot::channel();
    let (_exit, exited) = oneshot::channel();
    let started = Arc::new(AtomicUsize::new(0));
    let dropped = Arc::new(AtomicUsize::new(0));
    let callback: HostFunction = {
        let (started, dropped) = (started.clone(), dropped.clone());
        Arc::new(move |_| {
            started.fetch_add(1, Ordering::Relaxed);
            let guard = Dropped(dropped.clone());
            Box::pin(async move {
                let _guard = guard;
                std::future::pending().await
            })
        })
    };
    let session = tokio::spawn(run(
        peer,
        inbox,
        ready,
        Callbacks {
            functions: HashMap::from([("wait".into(), callback)]),
            deadline: Duration::from_secs(60),
            capacity: 1,
        },
        Duration::from_secs(5),
        Output::default(),
        exited,
    ));
    let until = |counter: Arc<AtomicUsize>, value: usize| async move {
        timeout(Duration::from_secs(1), async {
            while counter.load(Ordering::Relaxed) < value {
                tokio::task::yield_now().await;
            }
        })
        .await
        .is_ok()
    };
    guest
        .write_all(&protocol::host_call_frame("wait", 0))
        .await
        .unwrap();
    assert!(
        until(started.clone(), 1).await,
        "the callback did not start"
    );
    let cancel = protocol::message_frame(vec![
        (Value::atom("type"), Value::atom("host_call_cancel")),
        (Value::atom("reply_to"), Value::Binary(vec![0])),
    ]);
    guest.write_all(&cancel).await.unwrap();
    assert!(
        until(dropped.clone(), 1).await,
        "the callback was not aborted"
    );
    // With one slot, the next call starts only if the cancelled call freed it.
    guest
        .write_all(&protocol::host_call_frame("wait", 1))
        .await
        .unwrap();
    assert!(
        until(started.clone(), 2).await,
        "the next callback did not start"
    );
    assert!(!session.is_finished());
    session.abort();
}

#[tokio::test]
async fn a_call_reusing_a_live_token_is_dropped() {
    let (mut guest, peer) = tokio::io::duplex(1024);
    let (_client, inbox) = Client::new(16, None, 0, None);
    let (ready, _boot) = oneshot::channel();
    let (_exit, exited) = oneshot::channel();
    let counter = |count: Arc<AtomicUsize>| -> HostFunction {
        Arc::new(move |_| {
            count.fetch_add(1, Ordering::Relaxed);
            Box::pin(std::future::pending())
        })
    };
    let (waits, lasts) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let session = tokio::spawn(run(
        peer,
        inbox,
        ready,
        Callbacks {
            functions: HashMap::from([
                ("wait".into(), counter(waits.clone())),
                ("last".into(), counter(lasts.clone())),
            ]),
            deadline: Duration::from_secs(60),
            capacity: 3,
        },
        Duration::from_secs(5),
        Output::default(),
        exited,
    ));
    // Frames are handled in order, so once "last" starts, the second and
    // third calls have been handled.
    guest
        .write_all(&protocol::host_call_frame("wait", 0))
        .await
        .unwrap();
    guest
        .write_all(&protocol::host_call_frame("wait", 0))
        .await
        .unwrap();
    let malformed = protocol::message_frame(vec![
        (Value::atom("type"), Value::atom("host_call")),
        (Value::atom("name"), Value::from("wait")),
        (Value::atom("args"), Value::Integer(1.into())),
        (Value::atom("reply_to"), Value::Binary(vec![0])),
    ]);
    guest.write_all(&malformed).await.unwrap();
    guest
        .write_all(&protocol::host_call_frame("last", 1))
        .await
        .unwrap();
    timeout(Duration::from_secs(1), async {
        while lasts.load(Ordering::Relaxed) == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the last call did not start");
    assert_eq!(waits.load(Ordering::Relaxed), 1);
    // Neither the duplicate nor the malformed call was answered.
    let mut byte = [0];
    assert!(
        timeout(Duration::from_millis(200), guest.read_exact(&mut byte))
            .await
            .is_err()
    );
    assert!(!session.is_finished());
    session.abort();
}

#[tokio::test]
async fn after_the_guest_exits_a_buffered_fatal_frame_ends_the_session_with_its_reason() {
    let (mut guest, peer) = tokio::io::duplex(1024);
    let reason = b"kettlecorn-fatal-test";
    guest
        .write_all(&(1 + reason.len() as u32).to_be_bytes())
        .await
        .unwrap();
    guest.write_all(&[protocol::FATAL_TAG]).await.unwrap();
    guest.write_all(reason).await.unwrap();
    drop(guest);
    let (_client, inbox) = Client::new(16, None, 0, None);
    let (ready, _boot) = oneshot::channel();
    let (exit, exited) = oneshot::channel();
    exit.send(()).unwrap();
    let error = run(
        peer,
        inbox,
        ready,
        Callbacks {
            functions: HashMap::new(),
            deadline: Duration::from_secs(1),
            capacity: 4,
        },
        Duration::from_secs(5),
        Output::default(),
        exited,
    )
    .await
    .unwrap_err();
    assert!(
        error.to_string().contains("kettlecorn-fatal-test"),
        "{error:#}"
    );
}

#[tokio::test]
async fn snapshot_preflight_requires_boot_and_a_settled_transport() {
    fn approves(gate: &CaptureGate, position: FramePosition) -> bool {
        gate.wait_and_approve(position, NonZeroU32::MIN)
            .now_or_never()
            == Some(true)
    }

    let gate = Arc::<CaptureGate>::default();
    let _image = gate.arm(NonZeroU32::MIN, Release::Immediately);
    let (streams, peer) = crate::engine::streams::Streams::memory_with_gate(
        std::num::NonZeroUsize::new(128).unwrap(),
        Some(gate.clone()),
    );
    let mut guest_input = Box::into_pin(streams.stdin.async_stream());
    let mut guest_output = Box::into_pin(streams.stdout.async_stream());
    let (_client, inbox) = Client::new(1, None, 0, Some(gate.clone()));
    let (ready, boot) = oneshot::channel();
    let (_exit, exited) = oneshot::channel();
    let release = Arc::new(tokio::sync::Notify::new());
    let callback: HostFunction = {
        let release = release.clone();
        Arc::new(move |_| {
            let release = release.clone();
            Box::pin(async move {
                release.notified().await;
                Ok(Value::atom("ok"))
            })
        })
    };
    let session = run(
        peer,
        inbox,
        ready,
        Callbacks {
            functions: [("hold".into(), callback)].into(),
            deadline: Duration::from_secs(5),
            capacity: 1,
        },
        Duration::from_secs(5),
        Output::default(),
        exited,
    );
    pin_mut!(session);
    let message = protocol::host_call_frame("hold", 0);
    let reply = protocol::reply(&[0], Ok(Value::atom("ok"))).unwrap();
    let boot_ready = protocol::message_frame(vec![
        (Value::atom("type"), Value::atom("kettlecorn")),
        (Value::atom("event"), Value::atom("boot_ready")),
        (
            Value::atom("embedded_api"),
            Value::from(protocol::EMBEDDED_API),
        ),
    ]);
    let mut position = FramePosition {
        from_guest: (message.len() + boot_ready.len()) as u64,
        to_guest: 0,
    };

    guest_output.write_all(&boot_ready).await.unwrap();
    guest_output.write_all(&message[..6]).await.unwrap();
    assert!(session.as_mut().now_or_never().is_none());
    boot.await.unwrap();
    assert!(!approves(&gate, position));

    guest_output.write_all(&message[6..]).await.unwrap();
    assert!(session.as_mut().now_or_never().is_none());
    assert!(!approves(&gate, position));

    release.notify_one();
    let mut bytes = vec![0; reply.len()];
    timeout(Duration::from_secs(5), async {
        tokio::select! {
            result = &mut session => panic!("transport stopped: {result:?}"),
            result = guest_input.read_exact(&mut bytes) => result.unwrap(),
        }
    })
    .await
    .unwrap();
    assert_eq!(bytes, reply);
    assert!(session.as_mut().now_or_never().is_none());
    assert!(!approves(&gate, position));

    position.to_guest = reply.len() as u64;
    assert!(approves(&gate, position));
}
