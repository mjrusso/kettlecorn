defmodule Kettlecorn.LiveCheckpointTest do
  use ExUnit.Case, async: false

  alias Kettlecorn.VM.Checkpoint

  @moduletag :integration
  @moduletag :tmp_dir
  @moduletag timeout: 180_000

  test "staging an application omits its checkpoint cache", %{tmp_dir: tmp} do
    assert {:ok, %{dir: app}} =
             Kettlecorn.Source.compile(%{"lib/cache_app.ex" => "defmodule CacheApp do\nend"},
               runtime: TestRuntime.runtime(),
               app: :cache_app,
               out: Path.join(tmp, "app")
             )

    cache = Path.join(app, "cache")
    File.mkdir_p!(cache)
    File.chmod!(cache, 0o700)
    File.write!(Path.join(cache, "image.cwasm"), "private snapshot")
    File.write!(Path.join(app, "keep"), "app data")
    File.ln_s!(cache, Path.join(app, "cache-alias"))

    vm = TestRuntime.start_vm(app: app, cache_dir: cache, checkpointable: true)
    assert TestRuntime.value(vm, ~S|File.read!("/app/keep")|) == "app data"

    refute TestRuntime.value(
             vm,
             ~S|File.exists?("/app/cache") or File.exists?("/app/cache-alias")|
           )
  end

  test "a VM that exceeds the checkpoint worker limit still runs", %{tmp_dir: tmp} do
    vm = TestRuntime.start_vm(checkpointable: true, schedulers: 64, boot_timeout: 90_000)
    assert TestRuntime.value(vm, ":wasm.snapshot_status()") == :unavailable

    assert {:error, {:checkpoint_failed, :capture_refused}} =
             Kettlecorn.save_checkpoint(vm, Path.join(tmp, "overflow.kc"))

    assert TestRuntime.value(vm, "6 * 7") == 42
  end

  test "capture waits for a guest call after its caller receives a timeout", %{tmp_dir: tmp} do
    vm = TestRuntime.start_vm(checkpointable: true)

    assert TestRuntime.value(vm, ~S"""
           pid = spawn(fn ->
             receive do
               {:"$gen_call", from, :slow} ->
                 Process.sleep(3_000)
                 GenServer.reply(from, :done)
             end
           end)

           Process.register(pid, :checkpoint_slow_call)
           """)

    assert {:error, :timeout} = Kettlecorn.call(vm, :checkpoint_slow_call, :slow, 100)

    assert {:error, :requests_unsettled} =
             Kettlecorn.save_checkpoint(vm, Path.join(tmp, "early.kc"), 100)

    assert {:ok, _digest} = Kettlecorn.save_checkpoint(vm, Path.join(tmp, "settled.kc"))
  end

  test "restores a CLI boot checkpoint with the capture memory limit", %{tmp_dir: tmp} do
    runtime = TestRuntime.runtime()
    cli = Path.join([runtime, "bin", "kettlecorn-run"])
    archive = Path.join(tmp, "boot.kc")
    max_memory = 128 * 1024 * 1024

    assert {hex_digest, 0} =
             System.cmd("bash", [
               cli,
               "--max-memory",
               Integer.to_string(max_memory),
               "--checkpoint-timeout",
               "90s",
               "--save-checkpoint",
               archive
             ])

    digest = hex_digest |> String.trim() |> Base.decode16!(case: :mixed)

    assert_raise ArgumentError, ~r/from 0 through 4,194,303/, fn ->
      Kettlecorn.start(
        runtime: runtime,
        checkpoint: {archive, digest, 4_194_304},
        max_memory: max_memory
      )
    end

    vm =
      TestRuntime.start_vm(
        checkpoint: {archive, digest, 4_194_303},
        max_memory: max_memory,
        boot_timeout: 90_000
      )

    assert TestRuntime.value(vm, "Enum.sum(1..10)") == 55
  end

  test "restores an Elixir boot checkpoint in the CLI", %{tmp_dir: tmp} do
    runtime = TestRuntime.runtime()
    cli = Path.join([runtime, "bin", "kettlecorn-run"])
    archive = Path.join(tmp, "headless.kc")
    max_memory = 128 * 1024 * 1024

    source = %{
      "lib/headless.ex" => ~S"""
      defmodule HeadlessSnapshot do
        use Application

        def start(_type, []) do
          {:ok, spawn_link(fn ->
            case IO.gets("") do
              "continue\n" ->
                IO.puts("restored from Elixir")
                :erlang.halt(0)

              _ ->
                :erlang.halt(1)
            end
          end)}
        end
      end
      """
    }

    assert {:ok, %{dir: app}} =
             Kettlecorn.Source.compile(source,
               runtime: runtime,
               app: :headless_snapshot,
               mod: HeadlessSnapshot,
               out: Path.join(tmp, "app")
             )

    assert {:ok, digest} =
             Kettlecorn.save_boot_checkpoint(
               archive,
               TestRuntime.opts(app: app, max_memory: max_memory, boot_timeout: 90_000)
             )

    assert {"restored from Elixir\n", 0} =
             System.cmd("bash", [
               "-c",
               ~S[printf 'continue\n' | "$@"],
               "restore",
               cli,
               "--max-memory",
               Integer.to_string(max_memory),
               "--restore-checkpoint",
               archive,
               "--checkpoint-digest",
               Base.encode16(digest, case: :lower),
               "--checkpoint-generation",
               "1"
             ])
  end

  test "restores guest certificates after the source PEM file is removed", %{tmp_dir: tmp} do
    %{cert: certificate} = :public_key.pkix_test_root_cert("Kettlecorn checkpoint test", [])
    pem_data = :public_key.pem_encode([{:Certificate, certificate, :not_encrypted}])
    pem = Path.join(tmp, "ca.pem")
    File.write!(pem, pem_data)

    options = [network: true, cacerts: pem]
    vm = TestRuntime.start_vm([checkpointable: true] ++ options)
    archive = Path.join(tmp, "certificates.kc")
    assert {:ok, digest} = Kettlecorn.save_checkpoint(vm, archive)
    File.rm!(pem)

    restored = TestRuntime.start_vm([checkpoint: {archive, digest, 0}] ++ options)

    assert TestRuntime.value(restored, ~S|File.read!(System.fetch_env!("KETTLECORN_CACERTFILE"))|) ==
             pem_data
  end

  test "saves and resumes a paused VM, then migrates one restored copy again", %{tmp_dir: tmp} do
    source = TestRuntime.start_vm(checkpointable: true)
    assert TestRuntime.value(source, ~S'File.write!("/tmp/checkpoint", "source"); 23') == 23

    archive = Path.join(tmp, "first.kc")
    assert {:ok, digest, pause} = Kettlecorn.pause_and_save_checkpoint(source, archive)
    assert {:error, :checkpoint_in_progress} = Kettlecorn.eval(source, "1")
    assert :ok = Kettlecorn.resume_checkpoint(pause)

    assert {:error, {:checkpoint_failed, :destination_exists}} =
             Kettlecorn.pause_and_save_checkpoint(source, archive)

    assert {:ok, _retry} = Kettlecorn.save_checkpoint(source, Path.join(tmp, "retry.kc"))
    assert TestRuntime.value(source, ~S'File.read!("/tmp/checkpoint")') == "source"

    first = TestRuntime.start_vm(checkpoint: {archive, digest, 1})
    sibling = TestRuntime.start_vm(checkpoint: {archive, digest, 2})

    assert TestRuntime.value(first, ~S'File.write!("/tmp/checkpoint", "first"); 24') == 24
    second = Path.join(tmp, "second.kc")
    assert {:ok, second_digest} = Kettlecorn.save_checkpoint(first, second)
    grandchild = TestRuntime.start_vm(checkpoint: {second, second_digest, 3})
    assert TestRuntime.value(grandchild, ~S'File.read!("/tmp/checkpoint")') == "first"
    assert TestRuntime.value(sibling, ~S'File.read!("/tmp/checkpoint")') == "source"
    assert TestRuntime.value(first, ~S'File.read!("/tmp/checkpoint")') == "first"

    uniques =
      for vm <- [source, first, sibling, grandchild] do
        TestRuntime.value(vm, ~S'Integer.to_string(:erlang.unique_integer([:positive]))')
      end

    assert [_, _, _, _] = Enum.uniq(uniques)

    assert {:error, {:vm_down, {:exit_status, _, diagnostic}}} =
             Kettlecorn.start(TestRuntime.opts(checkpoint: {second, <<0::256>>, 4}))

    assert diagnostic =~ "checkpoint payload digest"

    corrupt = Path.join(tmp, "corrupt.kc")
    File.cp!(second, corrupt)
    {:ok, file} = :file.open(corrupt, [:binary, :read, :write])
    {:ok, <<byte>>} = :file.pread(file, 4096, 1)
    :ok = :file.pwrite(file, 4096, <<Bitwise.bxor(byte, 1)>>)
    :ok = :file.close(file)

    assert {:error, {:vm_down, {:exit_status, _, diagnostic}}} =
             Kettlecorn.start(TestRuntime.opts(checkpoint: {corrupt, second_digest, 5}))

    assert diagnostic =~ "checkpoint payload digest"
  end

  test "a host call interrupted by an exception refuses the next capture only", %{tmp_dir: tmp} do
    source =
      TestRuntime.start_vm(checkpointable: true, handlers: %{"answer" => fn _ -> {:ok, 1} end})

    assert TestRuntime.value(source, """
           parent = self()

           caller = spawn(fn ->
             try do
               Kettlecorn.HostCalls.call("answer", %{}, -1)
             catch
               :error, :timeout_value -> send(parent, {:caught, self()})
             end

             receive do
               :stop -> :ok
             end
           end)

           receive do
             {:caught, ^caller} -> true
           end
           """) == true

    assert {:error, {:checkpoint_failed, :interrupted_host_call}} =
             Kettlecorn.save_checkpoint(source, Path.join(tmp, "interrupted.kc"))

    assert {:ok, _digest} = Kettlecorn.save_checkpoint(source, Path.join(tmp, "recovered.kc"))
  end

  test "an open file refuses capture until it is closed", %{tmp_dir: tmp} do
    vm = TestRuntime.start_vm(checkpointable: true)

    assert TestRuntime.value(vm, ~S"""
           parent = self()

           holder = spawn(fn ->
             file = File.open!("/tmp/held", [:write])
             send(parent, :opened)

             receive do
               :close -> File.close(file)
             end
           end)

           Process.register(holder, :holder)

           receive do
             :opened -> true
           end
           """) == true

    assert {:error, {:checkpoint_failed, :open_resources}} =
             Kettlecorn.save_checkpoint(vm, Path.join(tmp, "open.kc"))

    assert TestRuntime.value(vm, ~S"""
           ref = Process.monitor(:holder)
           send(:holder, :close)

           receive do
             {:DOWN, ^ref, _, _, _} -> true
           end
           """) == true

    assert {:ok, _digest} = Kettlecorn.save_checkpoint(vm, Path.join(tmp, "closed.kc"))
  end

  test "standard input written while a VM is paused reaches it after it resumes", %{
    tmp_dir: tmp
  } do
    vm = TestRuntime.start_vm(checkpointable: true)

    assert TestRuntime.value(vm, ~S"""
           spawn(fn -> :persistent_term.put(:stdin, IO.read(Process.whereis(:user), :eof)) end)
           1
           """) == 1

    archive = Path.join(tmp, "stdin.kc")
    assert {:ok, _digest, pause} = Kettlecorn.pause_and_save_checkpoint(vm, archive)
    Kettlecorn.write_stdin(vm, "after the cut\n")
    Kettlecorn.close_stdin(vm)
    assert :ok = Kettlecorn.resume_checkpoint(pause)

    read = ~S|:persistent_term.get(:stdin, nil)|

    assert Enum.find_value(1..50, fn _ ->
             TestRuntime.value(vm, read) || (Process.sleep(100) && nil)
           end) == "after the cut\n"
  end

  test "standard input held while paused counts against the input queue's frame limit", %{
    tmp_dir: tmp
  } do
    {:ok, vm} = Kettlecorn.start(TestRuntime.opts(checkpointable: true))
    ref = Process.monitor(vm)
    archive = Path.join(tmp, "frames.kc")
    assert {:ok, _digest, _pause} = Kettlecorn.pause_and_save_checkpoint(vm, archive)
    for _ <- 1..1_025, do: Kettlecorn.write_stdin(vm, "x")
    assert_receive {:DOWN, ^ref, :process, ^vm, {:shutdown, {:vm_down, :input_queue_full}}}, 5_000
  end

  test "standard input that fills the input queue before a capture arms doesn't fail it", %{
    tmp_dir: tmp
  } do
    vm = TestRuntime.start_vm(checkpointable: true)
    archive = Path.join(tmp, "full.kc")

    # Queue the capture request ahead of the input while the VM is suspended,
    # so the VM holds all of the input before the launcher answers the arm command.
    :ok = :sys.suspend(vm)
    capture = Task.async(fn -> Kettlecorn.save_checkpoint(vm, archive) end)
    wait_until(fn -> Process.info(vm, :message_queue_len) == {:message_queue_len, 1} end)
    for _ <- 1..1_024, do: Kettlecorn.write_stdin(vm, "x")
    :ok = :sys.resume(vm)

    assert {:ok, _digest} = Task.await(capture, 30_000)
    assert TestRuntime.value(vm, "1") == 1
  end

  test "held standard input waits for room in a backed-up port queue and keeps its order", %{
    tmp_dir: tmp
  } do
    test = self()

    wait = fn _args ->
      send(test, {:waiting, self()})

      receive do
        :go -> {:ok, 1}
      end
    end

    vm = TestRuntime.start_vm(checkpointable: true, handlers: %{"wait" => wait})
    large = :binary.copy("a", 256 * 1024)
    small = for n <- 1..1_024, do: "#{n},"
    expected = IO.iodata_to_binary([large, small])

    assert TestRuntime.value(vm, """
           user = Process.whereis(:user)
           spawn(fn -> :persistent_term.put(:stdin, IO.read(user, #{byte_size(expected)})) end)
           spawn(fn -> Kettlecorn.Host.call("wait", %{}, timeout: 60_000) end)
           1
           """) == 1

    assert_receive {:waiting, handler}, 30_000

    # A stopped launcher stops reading, so one large frame leaves the port busy.
    %{port: port} = :sys.get_state(vm)
    {:os_pid, pid} = Port.info(port, :os_pid)
    {_, 0} = System.cmd("kill", ["-STOP", to_string(pid)])
    on_exit(fn -> System.cmd("kill", ["-CONT", to_string(pid)], stderr_to_stdout: true) end)
    Kettlecorn.write_stdin(vm, large)

    # The pending host call keeps the capture draining until it times out.
    capture =
      Task.async(fn -> Kettlecorn.save_checkpoint(vm, Path.join(tmp, "busy.kc"), 1_000) end)

    wait_until(fn -> :sys.get_state(vm).live.status != :idle end)
    Enum.each(small, &Kettlecorn.write_stdin(vm, &1))
    # The reply joins the port queue behind the busy port.
    send(handler, :go)
    assert Task.await(capture, 30_000) == {:error, :timeout}

    state = :sys.get_state(vm)
    assert :queue.len(state.input) <= 1_024
    assert {_, bytes} = Checkpoint.held_stdin_usage(state.live)
    assert bytes > 0

    archive = Path.join(tmp, "next.kc")
    next_capture = Task.async(fn -> Kettlecorn.save_checkpoint(vm, archive, 30_000) end)

    wait_until(fn ->
      match?(%Kettlecorn.VM.Checkpoint.Drain{}, :sys.get_state(vm).live.status)
    end)

    {_, 0} = System.cmd("kill", ["-CONT", to_string(pid)])

    assert {:ok, digest} = Task.await(next_capture, 45_000)
    copy = TestRuntime.start_vm(checkpoint: {archive, digest, 0})

    wait_until(fn ->
      TestRuntime.value(copy, ~S|:persistent_term.get(:stdin, nil)|) == expected
    end)
  end

  test "standard input written during captures neither fails them nor is lost", %{
    tmp_dir: tmp
  } do
    vm = TestRuntime.start_vm(checkpointable: true)

    assert TestRuntime.value(vm, ~S"""
           spawn(fn -> :persistent_term.put(:stdin, IO.read(Process.whereis(:user), :eof)) end)
           1
           """) == 1

    writer =
      Task.async(fn ->
        Stream.iterate(1, &(&1 + 1))
        |> Enum.reduce_while([], fn i, written ->
          receive do
            :stop -> {:halt, written}
          after
            2 ->
              Kettlecorn.write_stdin(vm, "#{i}\n")
              {:cont, ["#{i}\n" | written]}
          end
        end)
      end)

    results = for n <- 1..5, do: Kettlecorn.save_checkpoint(vm, Path.join(tmp, "#{n}.kc"))
    send(writer.pid, :stop)
    written = writer |> Task.await() |> Enum.reverse() |> IO.iodata_to_binary()
    Kettlecorn.close_stdin(vm)

    assert [{:ok, _}, {:ok, _}, {:ok, _}, {:ok, _}, {:ok, _}] = results

    read = ~S|:persistent_term.get(:stdin, nil)|

    assert Enum.find_value(1..50, fn _ ->
             TestRuntime.value(vm, read) || (Process.sleep(100) && nil)
           end) == written
  end

  test "a timed out capture leaves the source running", %{tmp_dir: tmp} do
    archive = Path.join(tmp, "timed-out.kc")
    caller = self()

    wait = fn _ ->
      send(caller, {:in_callback, self()})

      receive do
        :release -> {:ok, 23}
      end
    end

    vm = TestRuntime.start_vm(checkpointable: true, handlers: %{"wait" => wait})

    task =
      Task.async(fn ->
        Kettlecorn.eval(vm, ~S'{:ok, value} = Kettlecorn.Host.call("wait"); value')
      end)

    assert_receive {:in_callback, callback}, 5_000
    assert {:error, :requests_unsettled} = Kettlecorn.save_checkpoint(vm, archive, 20)
    send(callback, :release)
    assert {:ok, %{"value" => 23}} = Task.await(task)
    refute File.exists?(archive)
    assert {:ok, _digest} = Kettlecorn.save_checkpoint(vm, archive)
  end

  test "a host callback still running after five seconds refuses capture", %{tmp_dir: tmp} do
    parent = self()

    wait = fn _ ->
      send(parent, {:in_callback, self()})

      receive do
        :release -> {:ok, 23}
      end
    end

    vm = TestRuntime.start_vm(checkpointable: true, handlers: %{"wait" => wait})

    assert TestRuntime.value(vm, ~S'''
           spawn(fn -> Kettlecorn.Host.call("wait", %{}, timeout: :infinity) end)
           true
           ''')

    assert_receive {:in_callback, callback}, 5_000

    started = System.monotonic_time(:millisecond)

    assert {:error, {:checkpoint_failed, :host_calls_pending}} =
             Kettlecorn.save_checkpoint(vm, Path.join(tmp, "pending.kc"), 7_000)

    assert System.monotonic_time(:millisecond) - started < 7_000
    send(callback, :release)
    assert TestRuntime.value(vm, "6 * 7") == 42
    assert {:ok, _digest} = Kettlecorn.save_checkpoint(vm, Path.join(tmp, "released.kc"))
  end

  test "a paused source resumes when the capture caller exits", %{tmp_dir: tmp} do
    archive = Path.join(tmp, "parked.kc")
    vm = TestRuntime.start_vm(checkpointable: true)
    parent = self()

    {owner, ref} =
      spawn_monitor(fn ->
        {:ok, _digest, cut} = Kettlecorn.pause_and_save_checkpoint(vm, archive)
        send(parent, {:parked, cut})

        receive do
          :stop -> :ok
        end
      end)

    assert_receive {:parked, cut}, 30_000
    assert File.regular?(archive)
    assert {:error, :checkpoint_in_progress} = Kettlecorn.eval(vm, "1")
    send(owner, :stop)
    assert_receive {:DOWN, ^ref, :process, ^owner, :normal}

    resumed =
      Enum.reduce_while(1..100, nil, fn _, _ ->
        case Kettlecorn.eval(vm, "23") do
          {:error, :checkpoint_in_progress} ->
            Process.sleep(10)
            {:cont, nil}

          reply ->
            {:halt, reply}
        end
      end)

    assert {:ok, %{"value" => 23}} = resumed
    assert {:error, :unknown_checkpoint} = Kettlecorn.resume_checkpoint(cut)
  end

  test "a resume timeout keeps admission closed until the guest replies", %{tmp_dir: tmp} do
    vm = TestRuntime.start_vm(checkpointable: true)
    archive = Path.join(tmp, "parked.kc")
    assert {:ok, _digest, pause} = Kettlecorn.pause_and_save_checkpoint(vm, archive)

    %{port: port} = :sys.get_state(vm)
    {:os_pid, pid} = Port.info(port, :os_pid)
    {_, 0} = System.cmd("kill", ["-STOP", to_string(pid)])

    try do
      assert {:error, :timeout} = Kettlecorn.resume_checkpoint(pause)
      assert {:error, :checkpoint_in_progress} = Kettlecorn.resume_checkpoint(pause)
      assert {:error, :checkpoint_in_progress} = Kettlecorn.eval(vm, "23")
    after
      {_, 0} = System.cmd("kill", ["-CONT", to_string(pid)])
    end

    wait_until(fn -> :sys.get_state(vm).live.status == :idle end)
    assert TestRuntime.value(vm, "23") == 23
  end

  defp wait_until(check) do
    if !check.() do
      Process.sleep(1)
      wait_until(check)
    end
  end
end
