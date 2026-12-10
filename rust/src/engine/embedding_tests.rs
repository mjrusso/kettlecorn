use super::{
    Cancellation, ExecutionOutcome, GuestOptions, Mode, RootOptions, Runtime, streams::Streams,
};
use std::num::NonZeroUsize;
use std::path::Path;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream};

fn fixture() -> Option<(Runtime, tempfile::TempDir, GuestOptions)> {
    let directory = std::env::var_os("KETTLECORN_TEST_RUNTIME")?;
    let directory = Path::new(&directory);
    let root = tempfile::tempdir().unwrap();
    let runtime = Runtime::load(directory).unwrap();
    let guest_root = root.path().join("root");
    runtime
        .populate_root(&guest_root, &RootOptions::default())
        .unwrap();
    let options = GuestOptions::new(guest_root);
    Some((runtime, root, options))
}

async fn frame(peer: &mut DuplexStream) -> Vec<u8> {
    let length = peer.read_u32().await.unwrap();
    assert!(length <= 1_048_576);
    let mut body = vec![0; length as usize];
    peer.read_exact(&mut body).await.unwrap();
    body
}

async fn ready(peer: &mut DuplexStream) {
    loop {
        let body = frame(peer).await;
        if body
            .windows(b"echo_ready".len())
            .any(|bytes| bytes == b"echo_ready")
        {
            return;
        }
    }
}

fn echo_options(options: &mut GuestOptions) {
    options.mode = Mode::Cli {
        iex: false,
        args: vec![
            "-e".into(),
            r#"
      pid = spawn(fn ->
        receive do {:wasm, value} -> Kettlecorn.Host.send(value) end
      end)
      Process.register(pid, :library_echo)
      Kettlecorn.Host.send(:echo_ready)
      Process.sleep(:infinity)
    "#
            .into(),
        ],
    };
}

async fn ping(peer: &mut DuplexStream) {
    let name = b"library_echo";
    let mut payload = vec![16, 0, 0, 0, 1, 0];
    payload.extend((name.len() as u32).to_be_bytes());
    payload.extend(name);
    payload.extend([131, 97, 42]);
    peer.write_u32(payload.len() as u32).await.unwrap();
    peer.write_all(&payload).await.unwrap();
    loop {
        let reply = frame(peer).await;
        if reply.first() == Some(&3) {
            assert!(reply.windows(10).any(|bytes| bytes == b"vm_message"));
            assert!(reply.windows(2).any(|bytes| bytes == [97, 42]));
            return;
        }
    }
}

#[tokio::test]
async fn framed_exchange_and_cancellation() {
    let Some((_runtime, _root, mut options)) = fixture() else {
        return;
    };
    let source = tempfile::tempdir().unwrap();
    let original = std::env::var_os("KETTLECORN_TEST_RUNTIME").unwrap();
    for name in ["manifest.json", "launch", "beam.wasm", "beam-http.wasm"] {
        std::os::unix::fs::symlink(Path::new(&original).join(name), source.path().join(name))
            .unwrap();
    }
    let runtime = Runtime::load(source.path()).unwrap();
    echo_options(&mut options);
    let prepared = runtime.prepare(options).unwrap();
    std::fs::remove_file(source.path().join("beam.wasm")).unwrap();
    std::fs::remove_file(source.path().join("beam-http.wasm")).unwrap();
    let (streams, mut peer) = Streams::memory(NonZeroUsize::new(4096).unwrap());
    let cancel = Cancellation::default();
    let host = async {
        ready(&mut peer).await;
        ping(&mut peer).await;
        cancel.cancel();
    };
    let (result, ()) = tokio::time::timeout(std::time::Duration::from_secs(300), async {
        tokio::join!(prepared.run(streams, cancel.clone()), host)
    })
    .await
    .unwrap();
    assert!(matches!(result, ExecutionOutcome::Cancelled), "{result:?}");
}

#[tokio::test]
async fn cancelling_busy_guest_leaves_another_guest_running() {
    let Some((runtime, _root, mut busy_options)) = fixture() else {
        return;
    };
    let (_, _other_root, mut other_options) = fixture().unwrap();
    busy_options.mode = Mode::Cli { iex: false, args: vec!["-e".into(),
        "Kettlecorn.Host.send(:echo_ready); Process.flag(:priority, :max); Stream.repeatedly(fn -> 1 end) |> Stream.run()".into()] };
    echo_options(&mut other_options);
    let prepared = runtime.prepare(busy_options).unwrap();
    let other_prepared = runtime.prepare(other_options).unwrap();
    let (busy_streams, mut busy_peer) = Streams::memory(NonZeroUsize::new(4096).unwrap());
    let (other_streams, mut other_peer) = Streams::memory(NonZeroUsize::new(4096).unwrap());
    let busy_cancel = Cancellation::default();
    let other_cancel = Cancellation::default();
    let host = async {
        ready(&mut busy_peer).await;
        ready(&mut other_peer).await;
        busy_cancel.cancel();
        ping(&mut other_peer).await;
        other_cancel.cancel();
    };
    let (busy, other, ()) = tokio::time::timeout(std::time::Duration::from_secs(300), async {
        tokio::join!(
            prepared.run(busy_streams, busy_cancel.clone()),
            other_prepared.run(other_streams, other_cancel.clone()),
            host
        )
    })
    .await
    .unwrap();
    assert!(matches!(busy, ExecutionOutcome::Cancelled), "{busy:?}");
    assert!(matches!(other, ExecutionOutcome::Cancelled), "{other:?}");
}

#[tokio::test]
async fn unframed_eof_is_guest_input() {
    let Some((runtime, _root, mut options)) = fixture() else {
        return;
    };
    options.framed = false;
    options.mode = Mode::Cli {
        iex: false,
        args: vec![
            "-e".into(),
            "IO.write(\"done:\" <> IO.read(:stdio, :eof))".into(),
        ],
    };
    let prepared = runtime.prepare(options).unwrap();
    let (streams, mut peer) = Streams::memory(NonZeroUsize::new(4096).unwrap());
    let host = async {
        peer.write_all(b"hello").await.unwrap();
        peer.shutdown().await.unwrap();
        let mut output = Vec::new();
        peer.read_to_end(&mut output).await.unwrap();
        assert_eq!(output, b"done:hello");
    };
    let (result, ()) = tokio::time::timeout(std::time::Duration::from_secs(300), async {
        tokio::join!(prepared.run(streams, Cancellation::default()), host)
    })
    .await
    .unwrap();
    assert!(
        matches!(result, ExecutionOutcome::Exited { code: 0 }),
        "{result:?}"
    );
}

#[tokio::test]
async fn reports_guest_exit_fuel_and_lifetime_outcomes() {
    let Some((runtime, _root, mut options)) = fixture() else {
        return;
    };
    options.framed = false;
    options.max_fuel = Some(100_000_000_000);
    for case in 0..3 {
        let mut options = options.clone();
        options.mode = Mode::Cli {
            iex: false,
            args: vec![
                "-e".into(),
                if case == 0 {
                    "System.halt(23)".into()
                } else {
                    "Stream.repeatedly(fn -> 1 end) |> Stream.run()".into()
                },
            ],
        };
        if case == 1 {
            options.max_fuel = Some(1);
        } else if case == 2 {
            options.max_lifetime = Some(std::time::Duration::from_secs(1));
        }
        let prepared = runtime.prepare(options).unwrap();
        let (streams, mut peer) = Streams::memory(NonZeroUsize::new(4096).unwrap());
        let host = async {
            peer.shutdown().await.unwrap();
            peer.read_to_end(&mut Vec::new()).await.unwrap();
        };
        let (outcome, ()) = tokio::time::timeout(std::time::Duration::from_secs(30), async {
            tokio::join!(prepared.run(streams, Cancellation::default()), host)
        })
        .await
        .unwrap();
        assert!(
            matches!(
                (case, &outcome),
                (0, ExecutionOutcome::Exited { code: 23 })
                    | (1, ExecutionOutcome::OutOfFuel)
                    | (2, ExecutionOutcome::Timeout)
            ),
            "{outcome:?}"
        );
    }
}

#[tokio::test]
async fn guest_boot_rejects_incompatible_copied_bundles() {
    let Some((runtime, _root, template)) = fixture() else {
        return;
    };
    let manifest: serde_json::Value =
        serde_json::from_slice(&std::fs::read(template.root.join("manifest.json")).unwrap())
            .unwrap();
    let metadata = serde_json::json!({
        "protocol": manifest["protocol"],
        "otp": manifest["otp"].as_str().unwrap().split('.').next().unwrap(),
        "elixir": manifest["elixir"],
    });
    for (key, value) in [
        ("protocol", serde_json::json!(0)),
        ("extra", serde_json::json!(true)),
    ] {
        let root = tempfile::tempdir().unwrap();
        let mut options = template.clone();
        options.root = root.path().join("root");
        runtime
            .populate_root(&options.root, &RootOptions::default())
            .unwrap();
        let app = options.root.join("app");
        std::fs::create_dir(&app).unwrap();
        std::fs::write(app.join("app"), "must_not_start").unwrap();
        std::fs::write(app.join("sys.config"), "[].\n").unwrap();
        let mut metadata = metadata.clone();
        metadata[key] = value;
        std::fs::write(
            app.join("kettlecorn.json"),
            serde_json::to_vec(&metadata).unwrap(),
        )
        .unwrap();
        let prepared = runtime.prepare(options).unwrap();
        let (streams, mut peer) = Streams::memory(NonZeroUsize::new(4096).unwrap());
        let host = async {
            let mut output = Vec::new();
            peer.read_to_end(&mut output).await.unwrap();
            output
        };
        let (outcome, output) = tokio::time::timeout(std::time::Duration::from_secs(30), async {
            tokio::join!(prepared.run(streams, Cancellation::default()), host)
        })
        .await
        .unwrap();
        assert!(
            matches!(outcome, ExecutionOutcome::Exited { code: 1 }),
            "{outcome:?}"
        );
        for expected in [
            b"boot_failed".as_slice(),
            b"incompatible cooked application",
        ] {
            assert!(
                output
                    .windows(expected.len())
                    .any(|bytes| bytes == expected)
            );
        }
    }
}

#[tokio::test]
async fn refused_capture_releases_workers_and_preserves_framed_io() {
    use crate::engine::snapshot::gate::{FramePosition, Release};
    use crate::protocol::{self, Event, Value};
    use std::num::NonZeroU32;

    for after_detach in [false, true] {
        let Some((runtime, _root, options)) = fixture() else {
            return;
        };
        let (start, checkpoint) =
            super::snapshot::prepare_checkpoint_source(runtime, options).unwrap();
        let gate = checkpoint.live.gate.clone();
        let (streams, mut peer) =
            Streams::memory_with_gate(NonZeroUsize::new(4096).unwrap(), Some(gate.clone()));
        let cancel = Cancellation::default();
        let host = async {
            let from_guest = booted(&mut peer).await;
            let attempt = after_detach.then(|| {
                std::os::unix::fs::symlink("missing", start.options().root.join("broken-link"))
                    .unwrap();
                gate.arm(NonZeroU32::MIN, Release::Immediately)
            });
            let checkpoint = Value::Tuple(vec![Value::binary("checkpoint"), Value::from(1u32)]);
            let request = protocol::call(1, "kettlecorn_snapshot", checkpoint, 20_000).unwrap();
            let mut position = FramePosition {
                from_guest,
                to_guest: request.len() as u64,
            };
            gate.publish(Some(position));
            peer.write_all(&request).await.unwrap();
            loop {
                let body = frame(&mut peer).await;
                position.from_guest += 4 + body.len() as u64;
                gate.publish(Some(position));
                if let Some(Event::Reply { id: 1, result }) = protocol::event(&body).unwrap() {
                    result.unwrap();
                    break;
                }
            }
            if let Some(mut attempt) = attempt {
                let error = attempt
                    .image
                    .try_recv()
                    .expect("snapshot point should have delivered a result")
                    .err()
                    .expect("root copy must fail");
                assert!(
                    error
                        .to_string()
                        .contains("checkpoint root contains a link")
                );
            }
            let value = eval(&mut peer, 2, "{:wasm.snapshot_status(), Enum.sum(1..100)}").await;
            assert_eq!(
                value,
                Value::Tuple(vec![Value::atom("refused"), Value::from(5050)])
            );
            cancel.cancel();
        };

        let (result, ()) = tokio::time::timeout(std::time::Duration::from_secs(120), async {
            tokio::join!(
                start.execute(streams, cancel.clone(), Some(checkpoint.live)),
                host
            )
        })
        .await
        .unwrap();
        assert!(matches!(result.unwrap(), ExecutionOutcome::Cancelled));
    }
}

async fn booted(peer: &mut DuplexStream) -> u64 {
    use crate::protocol::{self, Event};

    let mut bytes = 0;
    loop {
        let body = frame(peer).await;
        bytes += 4 + body.len() as u64;
        if let Some(Event::Ready(Some(1))) = protocol::event(&body).unwrap() {
            return bytes;
        }
    }
}

async fn reply(peer: &mut DuplexStream, id: u32) -> anyhow::Result<crate::Value> {
    use crate::protocol::{self, Event};

    loop {
        if let Some(Event::Reply {
            id: replied,
            result,
        }) = protocol::event(&frame(peer).await).unwrap()
            && replied == id
        {
            return result;
        }
    }
}

async fn eval(peer: &mut DuplexStream, id: u32, code: &str) -> crate::Value {
    use crate::protocol::{self, Value};

    let request = Value::Tuple(vec![
        Value::atom("eval"),
        Value::binary(code),
        Value::map([
            (Value::binary("timeout_ms"), Value::from(15_000)),
            (Value::binary("finish_timeout_ms"), Value::from(5_000)),
            (Value::binary("language"), Value::binary("elixir")),
            (
                Value::binary("value_limits"),
                protocol::evaluation_value_limits(),
            ),
        ]),
    ]);
    peer.write_all(&protocol::call(id, "kettlecorn_evaluator", request, 20_000).unwrap())
        .await
        .unwrap();
    let (status, result) = reply(peer, id).await.unwrap().into_pair().unwrap();
    assert_eq!(status.as_atom(), Some("ok"));
    let (status, result) = result.into_pair().unwrap();
    assert_eq!(status.as_atom(), Some("ok"), "{result:?}");
    result.get_binary("value").unwrap().clone()
}

#[tokio::test]
async fn a_checkpoint_resumes_in_two_stores_with_fresh_identities_and_clocks() {
    use crate::{ApplicationSpec, CompileOptions, CompileRequest, EvalOptions, Value, VmOptions};
    use std::time::Duration;

    let Some((runtime, work, _options)) = fixture() else {
        return;
    };
    let bundle = runtime
        .compile(
            CompileRequest {
                application: ApplicationSpec {
                    name: "snapshot_boot".into(),
                    version: "0.1.0".into(),
                    applications: vec![
                        "kernel".into(),
                        "stdlib".into(),
                        "elixir".into(),
                        "crypto".into(),
                    ],
                    start_module: Some("Elixir.SnapshotBoot".into()),
                },
                sources: [(
                    "snapshot_boot.ex".into(),
                    br#"
                    defmodule SnapshotBoot do
                      use Application

                      def start(_, _) do
                        {:ok, value} = Kettlecorn.Host.call("snapshot_boot")
                        :persistent_term.put(:snapshot_boot_reply, value)
                        :crypto.strong_rand_bytes(32)
                        ref = make_ref()
                        monotonic = :erlang.unique_integer([:positive, :monotonic])
                        :persistent_term.put(:snapshot_boot_ids, {ref, monotonic})
                        :persistent_term.put(ref, :kept)
                        :persistent_term.put(:snapshot_processes, {start_probe(:automatic), start_probe(:explicit)})
                        :persistent_term.put(:snapshot_boot_time, {
                          :erlang.monotonic_time(:millisecond), :os.system_time(:millisecond)
                        })
                        Supervisor.start_link([], strategy: :one_for_one)
                      end

                      defp start_probe(seed) do
                        parent = self()
                        pid = spawn(fn ->
                          if seed == :explicit, do: :rand.seed(:exsss, {1, 2, 3})
                          :rand.bytes(16)
                          monitor = :erlang.monitor(:time_offset, :clock_service)
                          timer = Process.send_after(self(), :snapshot_timer, 120_000)
                          send(parent, {:probe_ready, self()})
                          receive do
                            {:CHANGE, ^monitor, :time_offset, :clock_service, offset} ->
                              receive do
                                {:sample, caller} ->
                                  send(caller, {
                                    self(), :rand.bytes(16), offset, Process.read_timer(timer)
                                  })
                              end
                          end
                        end)
                        receive do
                          {:probe_ready, ^pid} -> pid
                        end
                      end
                    end
                    "#
                    .to_vec(),
                )]
                .into(),
                dependencies: Vec::new(),
            },
            CompileOptions::default(),
        )
        .await
        .unwrap()
        .bundle;
    let mut options = VmOptions::default();
    options.boot_timeout = Duration::from_secs(240);
    let mut capture = options.clone();
    capture.app_dir = Some(bundle.path().to_owned());
    capture.register("snapshot_boot", |_| async { Ok(Value::from(23)) });
    let (start, checkpoint) = runtime
        .prepare_checkpointable(capture.clone())
        .await
        .unwrap();
    let start = start.with_wall_clock(LaggedWallClock(Duration::from_hours(1)));
    let source = runtime
        .start_prepared(capture, start, Some(checkpoint))
        .await
        .unwrap();
    let archive = work.path().join("boot.kc");
    let digest = source
        .capture_checkpoint(Duration::from_secs(60))
        .await
        .unwrap()
        .export(&archive)
        .await
        .unwrap();
    source.shutdown().await.result.unwrap();
    let restore = runtime
        .import_checkpoint(options, &archive, digest)
        .await
        .unwrap();

    struct Observation {
        saved_reference: Value,
        reference: Value,
        unique: Value,
        monotonic: num_bigint::BigInt,
        random: Value,
        automatic_seed: Value,
        explicit_seed: Value,
    }
    let mut observations = Vec::new();
    for generation in [0, super::snapshot::GENERATIONS - 1] {
        let vm = restore.start(generation).await.unwrap();
        let result = vm
            .eval(
                r#"
                {saved_ref, saved_monotonic} = :persistent_term.get(:snapshot_boot_ids)
                {boot_monotonic, boot_wall} = :persistent_term.get(:snapshot_boot_time)
                {automatic, explicit} = :persistent_term.get(:snapshot_processes)
                sample = fn pid ->
                  send(pid, {:sample, self()})
                  receive do
                    {^pid, draw, offset, remaining} ->
                      true = offset == :erlang.time_offset()
                      true = is_integer(remaining) and remaining > 0
                      Base.encode16(draw)
                  after
                    2_000 -> raise "time-offset monitor did not receive the rebase"
                  end
                end
                os_time = :os.system_time(:millisecond)
                true = os_time - boot_wall > 3_500_000
                true = abs(os_time - :erlang.system_time(:millisecond)) < 500
                true = :erlang.monotonic_time(:millisecond) - boot_monotonic in 0..15_000
                {
                  :wasm.snapshot_status(),
                  :persistent_term.get(:snapshot_boot_reply), :persistent_term.get(saved_ref),
                  :erlang.term_to_binary(saved_ref) |> Base.encode16(),
                  :erlang.term_to_binary(make_ref()) |> Base.encode16(),
                  :erlang.unique_integer([:positive]),
                  saved_monotonic, :erlang.unique_integer([:positive, :monotonic]),
                  Base.encode16(:crypto.strong_rand_bytes(32)),
                  sample.(automatic), sample.(explicit)
                }
                "#,
                EvalOptions {
                    timeout: Duration::from_secs(15),
                    ..EvalOptions::default()
                },
            )
            .await
            .unwrap()
            .result
            .unwrap()
            .value;
        let Some(Value::Tuple(fields)) = result else {
            panic!("unexpected snapshot evaluation: {result:?}");
        };
        let [
            status,
            reply,
            preserved,
            saved_reference,
            reference,
            unique @ Value::Integer(_),
            Value::Integer(saved_monotonic),
            Value::Integer(monotonic),
            random,
            automatic_seed,
            explicit_seed,
        ] = fields.as_slice()
        else {
            panic!("unexpected snapshot fields: {fields:?}");
        };
        assert!(matches!(random, Value::Binary(bytes) if bytes.len() == 64));
        assert_eq!(
            [status.clone(), reply.clone(), preserved.clone()],
            [
                Value::atom("restored_checkpointable"),
                Value::from(23),
                Value::atom("kept")
            ]
        );
        assert!(monotonic > saved_monotonic);
        assert_ne!(reference, saved_reference);
        observations.push(Observation {
            saved_reference: saved_reference.clone(),
            reference: reference.clone(),
            unique: unique.clone(),
            monotonic: monotonic.clone(),
            random: random.clone(),
            automatic_seed: automatic_seed.clone(),
            explicit_seed: explicit_seed.clone(),
        });
        vm.shutdown().await.result.unwrap();
    }
    let [first, second] = observations.as_slice() else {
        unreachable!()
    };
    assert_eq!(first.saved_reference, second.saved_reference);
    assert_ne!(first.reference, second.reference);
    assert_ne!(first.unique, second.unique);
    assert!(first.monotonic < second.monotonic);
    assert_ne!(first.random, second.random);
    assert_ne!(first.automatic_seed, second.automatic_seed);
    assert_eq!(first.explicit_seed, second.explicit_seed);
}

#[derive(Clone, Copy)]
struct LaggedWallClock(Duration);

impl wasmtime_wasi::HostWallClock for LaggedWallClock {
    fn resolution(&self) -> Duration {
        wasmtime_wasi::clocks::WallClock::new().resolution()
    }

    fn now(&self) -> Duration {
        wasmtime_wasi::clocks::WallClock::new()
            .now()
            .saturating_sub(self.0)
    }
}
