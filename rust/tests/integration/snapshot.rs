use crate::support::{compile, request, value};
use kettlecorn::{CacheLocation, Error, NetworkAccess, Value, VmOptions};
use std::num::NonZeroUsize;
use std::os::unix::fs::DirBuilderExt;
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[tokio::test]
async fn app_staging_omits_the_checkpoint_cache_for_all_vm_starts() {
    let runtime = crate::support::require_runtime!();
    let work = tempfile::tempdir().unwrap();
    let app = work.path().join("app");
    let cache = app.join("cache");
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&cache)
        .unwrap();
    std::fs::write(cache.join("image.cwasm"), "private snapshot").unwrap();
    std::fs::write(app.join("keep"), "app data").unwrap();
    std::os::unix::fs::symlink(&cache, app.join("cache-alias")).unwrap();

    let mut options = VmOptions::default();
    options.app_dir = Some(app);
    options.cache = CacheLocation::Directory(cache);

    for checkpointable in [false, true] {
        let vm = if checkpointable {
            runtime.start_checkpointable(options.clone()).await
        } else {
            runtime.start(options.clone()).await
        }
        .unwrap();
        assert_eq!(
            value(&vm, r#"Enum.sort(File.ls!("/app"))"#).await,
            Some(Value::List(vec![Value::binary("keep")]))
        );
        vm.shutdown().await.result.unwrap();
    }
}

#[tokio::test]
async fn capture_waits_for_the_guest_after_a_proxy_timeout() {
    let runtime = crate::support::require_runtime!();
    let vm = runtime
        .start_checkpointable(VmOptions::default())
        .await
        .unwrap();
    assert_eq!(
        value(
            &vm,
            r#"
            pid = spawn(fn ->
              receive do
                {:"$gen_call", from, :slow} ->
                  Process.sleep(3_000)
                  GenServer.reply(from, :done)
              end
            end)

            Process.register(pid, :checkpoint_slow_call)
            "#
        )
        .await,
        Some(Value::atom("true"))
    );
    assert!(matches!(
        vm.call_with_timeout(
            "checkpoint_slow_call",
            Value::atom("slow"),
            Duration::from_millis(100)
        )
        .await,
        Err(Error::Deadline)
    ));
    assert!(matches!(
        vm.capture_checkpoint(Duration::from_millis(100)).await,
        Err(Error::RequestsUnsettled)
    ));
    vm.capture_checkpoint(Duration::from_secs(30))
        .await
        .unwrap();
    vm.shutdown().await.result.unwrap();
}

#[tokio::test]
async fn an_interrupted_host_call_refuses_capture_after_an_earlier_refusal() {
    let runtime = crate::support::require_runtime!();
    let mut options = VmOptions::checkpointable();
    options.host_call_timeout = Duration::from_secs(60);
    let (release, released) = tokio::sync::watch::channel(false);
    let pending_started = Arc::new(tokio::sync::Notify::new());
    for name in ["abandoned", "pending"] {
        let released = released.clone();
        let started = (name == "pending").then(|| pending_started.clone());
        options.register(name, move |_| {
            let mut released = released.clone();
            let started = started.clone();
            async move {
                if let Some(started) = started {
                    started.notify_one();
                }
                released.wait_for(|released| *released).await.unwrap();
                Ok(Value::from(7))
            }
        });
    }
    let vm = runtime.start_checkpointable(options).await.unwrap();
    assert_eq!(
        value(
            &vm,
            r#"
            {:error, :timeout} = Kettlecorn.Host.call("abandoned", %{}, timeout: 50)
            spawn(fn -> Kettlecorn.Host.call("pending", %{}, timeout: :infinity) end)
            true
            "#
        )
        .await,
        Some(Value::atom("true"))
    );
    tokio::time::timeout(Duration::from_secs(5), pending_started.notified())
        .await
        .expect("pending host callback did not start");

    let refusal = |result: Result<_, Error>| match result {
        Err(Error::Checkpoint(error)) => error.to_string(),
        Err(error) => panic!("expected a checkpoint refusal, got {error:?}"),
        Ok(_) => panic!("expected a checkpoint refusal, but capture succeeded"),
    };
    let capture = || vm.capture_checkpoint(Duration::from_secs(30));
    assert!(refusal(capture().await).contains("host_calls_pending"));
    release.send(true).unwrap();
    assert!(refusal(capture().await).contains("interrupted_host_call"));
    capture().await.unwrap();
    vm.shutdown().await.result.unwrap();
}

#[tokio::test]
async fn checkpoint_archives_round_trip_between_rust_and_the_cli() {
    let runtime = crate::support::require_runtime!();
    let runtime_path = crate::support::runtime_path().unwrap();
    let work = tempfile::tempdir().unwrap();
    let mut app = request(
        "checkpoint_interop",
        r#"
        defmodule CheckpointInterop do
          use Application
          def start(_, _) do
            :persistent_term.put(:checkpoint_interop, "saved at boot")

            {:ok, spawn_link(fn ->
              "read\n" = IO.gets("")
              IO.puts(:persistent_term.get(:checkpoint_interop))
              :erlang.halt(0)
            end)}
          end
        end
        "#,
    );
    app.application.start_module = Some("Elixir.CheckpointInterop".into());
    let bundle = compile(&runtime, app).await;
    let lifetime = Duration::from_secs(240);
    let mut options = VmOptions::checkpointable();
    options.max_lifetime = Some(lifetime);
    options.boot_timeout = lifetime;

    let cli = || {
        let mut command = Command::new("bash");
        command
            .arg(runtime_path.join("bin/kettlecorn-run"))
            .arg("--runtime")
            .arg(&runtime_path)
            .args(["--timeout", "240s"]);
        command
    };

    let mut capture = options.clone();
    capture.app_dir = Some(bundle.path().into());
    let source = runtime.start_checkpointable(capture).await.unwrap();
    assert_eq!(
        value(
            &source,
            r#":persistent_term.put(:checkpoint_interop, "saved by Rust")"#
        )
        .await,
        Some(Value::atom("ok"))
    );
    let rust_archive = work.path().join("rust.kc");
    let digest = source
        .capture_checkpoint(Duration::from_secs(30))
        .await
        .unwrap()
        .export(&rust_archive)
        .await
        .unwrap();
    source.shutdown().await.result.unwrap();

    let restore = || {
        let mut command = cli();
        command
            .arg("--restore-checkpoint")
            .arg(&rust_archive)
            .args([
                "--checkpoint-digest",
                &format!("{:x}", sha2::digest::Output::<sha2::Sha256>::from(digest)),
                "--checkpoint-generation",
                "0",
            ]);
        command
    };
    let mismatched = restore()
        .args(["--max-memory", &(256 * 1024 * 1024).to_string()])
        .output()
        .unwrap();
    assert!(!mismatched.status.success());
    assert!(
        String::from_utf8_lossy(&mismatched.stderr)
            .contains("checkpoint runtime or launch settings differ from capture")
    );

    let input = work.path().join("input");
    std::fs::write(&input, "read\n").unwrap();
    let restored = restore()
        .stdin(std::fs::File::open(input).unwrap())
        .output()
        .unwrap();
    assert!(
        restored.status.success(),
        "{}",
        String::from_utf8_lossy(&restored.stderr)
    );
    assert_eq!(restored.stdout, b"saved by Rust\n");

    let cli_archive = work.path().join("cli.kc");
    let saved = cli()
        .arg("--app")
        .arg(bundle.path())
        .args(["--checkpoint-timeout", "240s", "--save-checkpoint"])
        .arg(&cli_archive)
        .output()
        .unwrap();
    assert!(
        saved.status.success(),
        "{}",
        String::from_utf8_lossy(&saved.stderr)
    );
    let digest_hex = std::str::from_utf8(&saved.stdout).unwrap().trim();
    assert_eq!(digest_hex.len(), 64);
    let digest = std::array::from_fn(|index| {
        u8::from_str_radix(&digest_hex[index * 2..index * 2 + 2], 16).unwrap()
    });
    let prepared = runtime
        .import_checkpoint(options, cli_archive, digest)
        .await
        .unwrap();
    let restored = prepared.start(0).await.unwrap();
    assert_eq!(
        value(&restored, ":persistent_term.get(:checkpoint_interop)").await,
        Some(Value::binary("saved at boot"))
    );
    restored.shutdown().await.result.unwrap();
}

#[tokio::test]
async fn authenticates_boot_images_and_reuses_them_with_fresh_private_roots() {
    let runtime = crate::support::require_runtime!();
    let work = tempfile::tempdir().unwrap();
    let mut app = request(
        "snapshot_app",
        r#"
      defmodule SnapshotApp do
        use Application
        def start(_, _) do
          {:ok, state} = Kettlecorn.Host.call("boot")
          :persistent_term.put(__MODULE__, state)
          File.write!("/boot-file", "saved during boot")
          Supervisor.start_link([], strategy: :one_for_one)
        end
      end
    "#,
    );
    app.application.start_module = Some("Elixir.SnapshotApp".into());
    let bundle = compile(&runtime, app).await;
    let mut options = VmOptions::default();
    options.boot_timeout = Duration::from_secs(240);
    options.app_dir = Some(bundle.path().into());
    let mut capture = options.clone();
    capture.register("boot", |_| async { Ok(Value::from(42)) });
    let source = runtime.start_checkpointable(capture).await.unwrap();
    let archive = work.path().join("boot.kc");
    let digest = source
        .capture_checkpoint(Duration::from_secs(30))
        .await
        .unwrap()
        .export(&archive)
        .await
        .unwrap();
    source.shutdown().await.result.unwrap();
    options.app_dir = None;
    options.cache = CacheLocation::Directory(work.path().join("restore-cache"));

    let mut changed = options.clone();
    changed.network = NetworkAccess::Any;
    assert!(matches!(
        runtime.import_checkpoint(changed, &archive, digest).await,
        Err(Error::Checkpoint(error)) if error.to_string().contains("launch settings differ")
    ));

    let calls = Arc::new(Mutex::new(Vec::new()));
    let observed = calls.clone();
    options.register("evaluate", move |args| {
        let observed = observed.clone();
        async move {
            observed.lock().unwrap().push(args.clone());
            Ok(args.get_binary("number").unwrap().clone())
        }
    });
    let restore = runtime
        .import_checkpoint(options.clone(), &archive, digest)
        .await
        .unwrap();
    let first = restore.start(0).await.unwrap();
    let second = restore.start(1).await.unwrap();
    assert_eq!(
        value(&first, r#"File.write!("/first-vm", "private")"#).await,
        Some(Value::atom("ok"))
    );
    assert_eq!(
        value(&second, r#"File.exists?("/first-vm")"#).await,
        Some(Value::atom("false"))
    );
    for vm in [&first, &second] {
        assert_eq!(
            value(vm, r#"File.read!("/boot-file")"#).await,
            Some(Value::binary("saved during boot"))
        );
        assert_eq!(
            value(
                vm,
                r#"
              number = :persistent_term.get(SnapshotApp)
              {:ok, reply} = Kettlecorn.Host.call("evaluate", %{"number" => number})
              reply
            "#
            )
            .await,
            Some(Value::from(42))
        );
    }
    {
        let observed = calls.lock().unwrap();
        assert_eq!(observed.len(), 2);
        assert_eq!(observed[0], observed[1]);
    }
    first.shutdown().await.result.unwrap();
    second.shutdown().await.result.unwrap();

    let shortcut = work.path().join("shortcut.kc");
    std::os::unix::fs::symlink(&archive, &shortcut).unwrap();
    assert!(matches!(
        runtime
            .import_checkpoint(options.clone(), &shortcut, digest)
            .await,
        Err(Error::Checkpoint(_))
    ));

    std::fs::OpenOptions::new()
        .write(true)
        .open(&archive)
        .unwrap()
        .set_len(50)
        .unwrap();
    assert!(matches!(
        runtime.import_checkpoint(options, &archive, digest).await,
        Err(Error::Checkpoint(_))
    ));
}

#[tokio::test]
async fn live_checkpoint_continues_the_source_and_starts_independent_copies() {
    use kettlecorn::EvalOptions;
    use tokio::sync::Notify;

    let runtime = crate::support::require_runtime!();
    let mut options = VmOptions::default();
    options.boot_timeout = Duration::from_secs(240);
    let calls = Arc::new(Mutex::new(Vec::new()));
    let observed = calls.clone();
    options.register("observe", move |args| {
        let observed = observed.clone();
        async move {
            observed
                .lock()
                .unwrap()
                .push(args.get_binary("step").unwrap().clone());
            Ok(Value::from(23))
        }
    });
    let called = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let started = called.clone();
    let proceed = release.clone();
    options.register("wait", move |_| {
        let started = started.clone();
        let proceed = proceed.clone();
        async move {
            started.notify_one();
            proceed.notified().await;
            Ok(Value::atom("ok"))
        }
    });
    let source = runtime.start_checkpointable(options).await.unwrap();
    assert_eq!(
        value(
            &source,
            r#"
          {:ok, 23} = Kettlecorn.Host.call("observe", %{"step" => "before"})
          {:ok, agent} = Agent.start(fn -> 23 end, name: :checkpoint_counter)
          timer = Process.send_after(agent, :checkpoint_timer, 600_000)
          :persistent_term.put(:checkpoint_timer, timer)
          File.write!("/tmp/checkpoint-file", "original")
        "#
        )
        .await,
        Some(Value::atom("ok"))
    );

    let busy = async {
        assert_eq!(
            value(
                &source,
                r#"{:ok, reply} = Kettlecorn.Host.call("wait"); reply"#
            )
            .await,
            Some(Value::atom("ok"))
        );
    };
    let cancel = async {
        called.notified().await;
        let mut checkpoint = Box::pin(source.checkpoint(Duration::from_secs(30)));
        tokio::select! {
            result = &mut checkpoint => panic!("checkpoint resolved with a request in flight: {:?}", result.err()),
            _ = tokio::time::sleep(Duration::from_millis(15)) => {}
        }
        assert!(matches!(
            source.eval("1", EvalOptions::default()).await,
            Err(Error::CheckpointInProgress)
        ));
        drop(checkpoint);
        release.notify_one();
    };
    tokio::join!(busy, cancel);

    assert_eq!(
        value(
            &source,
            r#"
          parent = self()
          pid = spawn(fn ->
            {:ok, file} = :file.open(~c"/tmp/checkpoint-file", [:raw, :read])
            send(parent, {:opened, self()})
            receive do
              {:close, caller} ->
                :ok = :file.close(file)
                send(caller, :closed)
            end
          end)
          :persistent_term.put(:checkpoint_file_owner, pid)
          receive do {:opened, ^pid} -> :ok end
        "#
        )
        .await,
        Some(Value::atom("ok"))
    );
    assert!(matches!(
        source.checkpoint(Duration::from_secs(20)).await,
        Err(Error::Checkpoint(_))
    ));
    assert_eq!(
        value(
            &source,
            r#"
          send(:persistent_term.get(:checkpoint_file_owner), {:close, self()})
          receive do :closed -> :ok end
        "#
        )
        .await,
        Some(Value::atom("ok"))
    );

    let checkpoint = source.checkpoint(Duration::from_secs(30)).await.unwrap();
    assert_eq!(
        value(&source, ":wasm.snapshot_status()").await,
        Some(Value::atom("released"))
    );
    let (first, second) = tokio::join!(checkpoint.start(0), checkpoint.start(1));
    let (first, second) = (first.unwrap(), second.unwrap());
    let mut references = std::collections::HashSet::new();
    let mut integers = std::collections::HashSet::new();
    for (vm, step) in [(&source, "source"), (&first, "first"), (&second, "second")] {
        let code = format!(
            r#"
          old = Agent.get_and_update(:checkpoint_counter, &{{&1, &1 + 1}})
          contents = File.read!("/tmp/checkpoint-file")
          File.write!("/tmp/checkpoint-file", "{step}")
          remaining = Process.read_timer(:persistent_term.get(:checkpoint_timer))
          true = is_integer(remaining) and remaining > 0
          {{:ok, 23}} = Kettlecorn.Host.call("observe", %{{"step" => "{step}"}})
          {{old, contents, Base.encode16(:erlang.term_to_binary(make_ref())), :erlang.unique_integer([:positive])}}
        "#
        );
        let Some(Value::Tuple(fields)) = value(vm, &code).await else {
            panic!("missing checkpoint observation");
        };
        let [
            counter,
            contents,
            Value::Binary(reference),
            Value::Integer(unique),
        ] = fields.as_slice()
        else {
            panic!("invalid checkpoint observation: {fields:?}");
        };
        assert_eq!(*counter, Value::from(23));
        assert_eq!(*contents, Value::binary("original"));
        assert!(references.insert(reference.clone()));
        assert!(integers.insert(unique.clone()));
    }
    assert_eq!(
        *calls.lock().unwrap(),
        ["before", "source", "first", "second"].map(Value::binary)
    );

    let later = source.checkpoint(Duration::from_secs(30)).await.unwrap();
    source.shutdown().await.result.unwrap();
    let third = later.start(2).await.unwrap();
    assert_eq!(
        value(
            &third,
            r#"{Agent.get(:checkpoint_counter, & &1), File.read!("/tmp/checkpoint-file")}"#
        )
        .await,
        Some(Value::Tuple(vec![Value::from(24), Value::binary("source")]))
    );
    for vm in [first, second, third] {
        vm.shutdown().await.result.unwrap();
    }
}

#[tokio::test]
async fn paused_checkpoint_holds_the_source_until_resume_or_drop() {
    use kettlecorn::EvalOptions;

    let runtime = crate::support::require_runtime!();
    let mut options = VmOptions::default();
    options.boot_timeout = Duration::from_secs(240);
    options.max_pending_requests = NonZeroUsize::new(1).unwrap();
    let source = runtime.start_checkpointable(options).await.unwrap();
    let Some(Value::Integer(before)) = value(
        &source,
        r#"
        {:ok, agent} = Agent.start(fn -> 23 end, name: :pause_counter)
        timer = Process.send_after(agent, :pause_timer, 60_000)
        :persistent_term.put(:pause_timer, timer)
        Process.read_timer(timer)
        "#,
    )
    .await
    else {
        panic!("expected time remaining on the guest timer");
    };
    let before = i64::try_from(before).unwrap();

    let timeout = Duration::from_secs(10);
    let started = std::time::Instant::now();
    let (captured, paused) = source.pause_checkpoint(timeout).await.unwrap();
    assert!(matches!(
        source.eval("1", EvalOptions::default()).await,
        Err(Error::CheckpointInProgress)
    ));
    assert!(matches!(
        source.pause_checkpoint(Duration::from_millis(20)).await,
        Err(Error::Deadline)
    ));
    tokio::time::sleep(timeout + Duration::from_millis(100)).await;
    paused.resume().await.unwrap();
    let Some(Value::Integer(after)) = value(
        &source,
        "Process.read_timer(:persistent_term.get(:pause_timer))",
    )
    .await
    else {
        panic!("expected the timer to remain active after resume");
    };
    let after = i64::try_from(after).unwrap();
    assert!(after <= before);
    assert!(started.elapsed().as_millis() as i64 - (before - after) >= 9_000);

    assert_eq!(
        value(&source, "Agent.update(:pause_counter, &(&1 + 1))").await,
        Some(Value::atom("ok"))
    );
    let copy = captured.prepare().await.unwrap().start(0).await.unwrap();
    assert_eq!(
        value(&copy, "Agent.get(:pause_counter, & &1)").await,
        Some(Value::from(23))
    );
    copy.shutdown().await.result.unwrap();

    let (_, parked) = source.pause_checkpoint(timeout).await.unwrap();
    drop(parked);
    let (_, parked) = source.pause_checkpoint(timeout).await.unwrap();
    source.shutdown().await.result.unwrap();
    assert!(matches!(parked.resume().await, Err(Error::Stopped)));
}

#[tokio::test]
async fn portable_checkpoint_uses_caller_assigned_generations() {
    use std::collections::HashSet;
    use std::io::{Read, Seek, Write};

    let runtime = crate::support::require_runtime!();
    let work = tempfile::tempdir().unwrap();
    let mut options = VmOptions::default();
    options.boot_timeout = Duration::from_secs(240);
    let source = runtime.start_checkpointable(options.clone()).await.unwrap();
    assert_eq!(
        value(
            &source,
            r#"
          {:ok, _} = Agent.start(fn -> 23 end, name: :portable_counter)
          File.mkdir_p!("/tmp/portable")
          File.write!("/tmp/portable/data", "captured")
        "#
        )
        .await,
        Some(Value::atom("ok"))
    );

    let checkpoint = source
        .capture_checkpoint(Duration::from_secs(30))
        .await
        .unwrap();
    let archive = work.path().join("shared.kc");
    let digest = checkpoint.export(&archive).await.unwrap();

    let unknown_format = work.path().join("unknown.kc");
    std::fs::write(&unknown_format, b"KCSNAP00").unwrap();
    assert!(matches!(
        runtime.import_checkpoint(options.clone(), &unknown_format, digest).await,
        Err(Error::Checkpoint(error)) if error.to_string().contains("unsupported checkpoint format")
    ));

    let malformed = work.path().join("malformed.kc");
    let mut header = [0; 58];
    std::fs::File::open(&archive)
        .unwrap()
        .read_exact(&mut header)
        .unwrap();
    header[54..].copy_from_slice(&1_u32.to_le_bytes());
    std::fs::write(&malformed, header).unwrap();
    use sha2::{Digest, Sha256};
    assert!(matches!(
        runtime.import_checkpoint(options.clone(), &malformed, Sha256::digest(header).into()).await,
        Err(Error::Checkpoint(error)) if error.to_string().contains("invalid checkpoint image length")
    ));

    let mut wider = options.clone();
    wider.network = NetworkAccess::Any;
    for (options, digest, expected) in [
        (options.clone(), [0; 32], "payload digest"),
        (wider, digest, "launch settings differ"),
    ] {
        assert!(matches!(
            runtime.import_checkpoint(options, &archive, digest).await,
            Err(Error::Checkpoint(error)) if error.to_string().contains(expected)
        ));
    }

    let corrupted = work.path().join("corrupt.kc");
    std::fs::copy(&archive, &corrupted).unwrap();
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&corrupted)
        .unwrap();
    file.seek(std::io::SeekFrom::Start(4096)).unwrap();
    let mut byte = [0; 1];
    file.read_exact(&mut byte).unwrap();
    file.seek(std::io::SeekFrom::Current(-1)).unwrap();
    file.write_all(&[byte[0] ^ 1]).unwrap();
    drop(file);
    assert!(matches!(
        runtime.import_checkpoint(options.clone(), &corrupted, digest).await,
        Err(Error::Checkpoint(error)) if error.to_string().contains("payload digest")
    ));

    let local = checkpoint.prepare().await.unwrap().start(0).await.unwrap();
    let imported = runtime
        .import_checkpoint(options.clone(), &archive, digest)
        .await
        .unwrap();
    assert!(matches!(
        imported.start(1 << 22).await,
        Err(Error::Checkpoint(error)) if error.to_string().contains("restore generation")
    ));
    let imported_again = runtime
        .import_checkpoint(options, &archive, digest)
        .await
        .unwrap();
    let (first, second, third) = tokio::join!(
        imported.start(1),
        imported.start(2),
        imported_again.start((1 << 22) - 1)
    );
    let (first, second, third) = (first.unwrap(), second.unwrap(), third.unwrap());

    let mut references = HashSet::new();
    let mut integers = HashSet::new();
    for (vm, label) in [
        (&source, "source"),
        (&local, "local"),
        (&first, "east 1"),
        (&second, "east 2"),
        (&third, "west"),
    ] {
        let code = format!(
            r#"
          old = Agent.get_and_update(:portable_counter, &{{&1, &1 + 1}})
          file = File.read!("/tmp/portable/data")
          File.write!("/tmp/portable/data", "{label}")
          {{old, file, Base.encode16(:erlang.term_to_binary(make_ref())), :erlang.unique_integer([:positive])}}
        "#
        );
        let Some(Value::Tuple(fields)) = value(vm, &code).await else {
            panic!("missing restore observation")
        };
        let [old, file, Value::Binary(reference), Value::Integer(unique)] = fields.as_slice()
        else {
            panic!("invalid restore observation: {fields:?}");
        };
        assert_eq!(*old, Value::from(23));
        assert_eq!(*file, Value::binary("captured"));
        assert!(references.insert(reference.clone()));
        assert!(integers.insert(unique.clone()));
    }
    for vm in [local, first, second, third, source] {
        vm.shutdown().await.result.unwrap();
    }
}

#[tokio::test]
async fn a_restored_checkpoint_can_be_migrated_again_with_its_remaining_fuel() {
    use kettlecorn::EvalOptions;
    use std::collections::HashSet;

    let runtime = crate::support::require_runtime!();
    let work = tempfile::tempdir().unwrap();
    let fuel = 6_000_000_000;
    let mut options = VmOptions::default();
    options.boot_timeout = Duration::from_secs(240);
    options.max_fuel = Some(fuel);
    let source = runtime.start_checkpointable(options.clone()).await.unwrap();
    assert_eq!(
        value(
            &source,
            r#"
            {:ok, _} = Agent.start(fn -> :rand.seed(:exsss); 23 end, name: :automatic)
            {:ok, _} = Agent.start(fn -> :rand.seed(:exsss, {1, 2, 3}); :ok end, name: :explicit)
            File.write!("/tmp/migration", "source")
            "#,
        )
        .await,
        Some(Value::atom("ok"))
    );
    let source_fuel = source.stats().fuel_consumed.unwrap();
    let checkpoint = source
        .capture_checkpoint(Duration::from_secs(30))
        .await
        .unwrap();
    let archive = work.path().join("first.kc");
    let digest = checkpoint.export(&archive).await.unwrap();
    let imported = runtime
        .import_checkpoint(options.clone(), &archive, digest)
        .await
        .unwrap();
    let (first, sibling) = tokio::try_join!(imported.start(0), imported.start(1)).unwrap();
    drop(imported);

    let retained = value(
        &first,
        r#"
        Agent.get(:automatic, fn _ -> :rand.export_seed() end)
        Agent.update(:automatic, &(&1 + 1))
        File.write!("/tmp/migration", "first")
        reference = make_ref()
        :persistent_term.put(:migration_reference, reference)
        Base.encode16(:erlang.term_to_binary(reference))
    "#,
    )
    .await
    .unwrap();
    let Some(Value::Integer(first_clock)) =
        value(&first, "System.monotonic_time(:microsecond)").await
    else {
        panic!("missing guest monotonic clock");
    };
    let first_fuel = first.stats().fuel_consumed.unwrap();
    let (checkpoint, parked) = first
        .pause_checkpoint(Duration::from_secs(30))
        .await
        .unwrap();
    let archive = work.path().join("second.kc");
    let digest = checkpoint.export(&archive).await.unwrap();
    let twice = runtime
        .import_checkpoint(options, &archive, digest)
        .await
        .unwrap()
        .start(2)
        .await
        .unwrap();
    parked.resume().await.unwrap();

    assert_eq!(
        value(
            &twice,
            r#"
        {Agent.get(:automatic, & &1), File.read!("/tmp/migration"),
          Base.encode16(:erlang.term_to_binary(:persistent_term.get(:migration_reference)))}
    "#
        )
        .await,
        Some(Value::Tuple(vec![
            Value::from(24),
            Value::binary("first"),
            retained
        ]))
    );
    let Some(Value::Integer(second_clock)) =
        value(&twice, "System.monotonic_time(:microsecond)").await
    else {
        panic!("missing restored monotonic clock");
    };
    assert!(second_clock >= first_clock);

    let mut references = HashSet::new();
    let mut integers = HashSet::new();
    let mut automatic_seeds = HashSet::new();
    let mut crypto_bytes = HashSet::new();
    let mut explicit_seed = None;
    for vm in [&source, &first, &sibling, &twice] {
        let Some(Value::Tuple(fields)) = value(
            vm,
            r#"
            {Base.encode16(:erlang.term_to_binary(make_ref())), :erlang.unique_integer([:positive]),
              Agent.get(:automatic, fn _ -> :erlang.term_to_binary(:rand.export_seed()) end),
              Agent.get(:explicit, fn _ -> :erlang.term_to_binary(:rand.export_seed()) end),
              :crypto.strong_rand_bytes(16)}
            "#,
        )
        .await
        else {
            panic!("missing identity and seed observation");
        };
        let [
            Value::Binary(reference),
            Value::Integer(integer),
            Value::Binary(automatic),
            Value::Binary(explicit),
            Value::Binary(crypto),
        ] = fields.as_slice()
        else {
            panic!("invalid identity and seed observation");
        };
        assert!(references.insert(reference.clone()));
        assert!(integers.insert(integer.clone()));
        assert!(automatic_seeds.insert(automatic.clone()));
        assert!(crypto_bytes.insert(crypto.clone()));
        assert_eq!(
            explicit_seed.get_or_insert_with(|| explicit.clone()),
            explicit
        );
    }
    for vm in [&source, &sibling] {
        assert_eq!(
            value(vm, r#"File.read!("/tmp/migration")"#).await,
            Some(Value::binary("source"))
        );
    }
    assert_eq!(
        value(&first, r#"File.read!("/tmp/migration")"#).await,
        Some(Value::binary("first"))
    );

    assert!(matches!(
        twice
            .eval(
                "Stream.repeatedly(fn -> :ok end) |> Stream.run()",
                EvalOptions {
                    timeout: Duration::from_secs(60),
                    ..EvalOptions::default()
                },
            )
            .await,
        Err(Error::Stopped)
    ));
    let shutdown = twice.shutdown().await;
    assert!(format!("{:#}", shutdown.result.unwrap_err()).contains("OutOfFuel"));
    assert!(shutdown.stats.fuel_consumed.unwrap() <= fuel - source_fuel - first_fuel);
    for vm in [source, first, sibling] {
        vm.shutdown().await.result.unwrap();
    }
}
