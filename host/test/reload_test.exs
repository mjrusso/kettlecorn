defmodule Kettlecorn.ReloadTest do
  # Compiles bundles in disposable guests, which are CPU-heavy.
  use ExUnit.Case, async: false

  @moduletag :tmp_dir
  @moduletag :integration

  defp version(tmp, n, extra \\ "") do
    compile(tmp, "v#{n}", """
    defmodule Counter do
      def version, do: #{n}

      def wait do
        receive do
          :stop -> :ok
        end
      end
    end
    #{extra}
    """)
  end

  defp compile(tmp, name, source) do
    {:ok, %{dir: dir}} =
      Kettlecorn.Source.compile(%{"lib/counter.ex" => source},
        app: :counter,
        out: Path.join(tmp, name),
        runtime: TestRuntime.runtime(),
        cache: false
      )

    dir
  end

  defp store(tmp, name, get, code_change, extra \\ "") do
    compile(tmp, name, """
    defmodule Store do
      use GenServer
      def init(state), do: {:ok, state}
      def handle_call(:get, _from, state), do: {:reply, #{get}, state}
      #{code_change}
    end
    #{extra}
    """)
  end

  defp value(vm, code) do
    {:ok, %{"value" => value}} = Kettlecorn.eval(vm, code)
    value
  end

  test "replaces, adds, and removes modules in a running VM", %{tmp_dir: tmp} do
    {:ok, vm} = Kettlecorn.start_link(TestRuntime.opts(app: version(tmp, 1), preload: :strict))
    assert value(vm, "Counter.version()") == 1

    v2 = version(tmp, 2, "defmodule Counter.Extra do\n  def hi, do: :hi\nend")
    assert {:ok, %{loaded: loaded, removed: [], unchanged: 0}} = Kettlecorn.reload(vm, v2)
    assert Enum.sort(loaded) == ["Elixir.Counter", "Elixir.Counter.Extra"]
    assert value(vm, "{Counter.version(), Counter.Extra.hi()}") == {2, :hi}

    assert value(vm, """
           supervisor = Kettlecorn.GuestSupervisor
           child = Kettlecorn.Reloader
           pid = Process.whereis(:kettlecorn_reloader)
           File.mkdir_p!("/app/reloads/orphan/counter/ebin")
           :ok = Supervisor.terminate_child(supervisor, child)
           {:ok, restarted} = Supervisor.restart_child(supervisor, child)
           pid != restarted
           """)

    refute value(vm, ~S{File.exists?("/app/reloads/orphan")})

    assert value(vm, """
           current = :code.which(Counter) |> List.to_string() |> Path.dirname()
           stale = "/app/reloads/stale/counter/ebin"
           File.mkdir_p!(stale)
           for file <- File.ls!(current) do
             File.write!(Path.join(stale, file), File.read!(Path.join(current, file)))
           end
           :code.add_pathz(String.to_charlist(stale))
           """)

    v3 = version(tmp, 3)
    beam = File.read!(Path.join(v3, "lib/counter/ebin/Elixir.Counter.beam"))

    assert {:ok, %{"value" => :ok}} =
             Kettlecorn.eval(
               vm,
               ~S|File.write!(List.to_string(:code.where_is_file(~c"Elixir.Counter.beam")), beam)|,
               binding: %{"beam" => beam}
             )

    assert value(vm, "Counter.version()") == 2

    assert {:ok, %{loaded: ["Elixir.Counter"], removed: ["Elixir.Counter.Extra"]}} =
             Kettlecorn.reload(vm, v3)

    assert value(vm, "{Counter.version(), :code.is_loaded(Counter.Extra)}") == {3, false}
    assert [_current] = value(vm, ~S{File.ls!("/app/reloads")})
  end

  test "reloads a bundle larger than the embedded Rust frame limit", %{tmp_dir: tmp} do
    {:ok, vm} = Kettlecorn.start_link(TestRuntime.opts(app: version(tmp, 1)))
    replacement = version(tmp, 2)
    priv = Path.join(replacement, "lib/counter/priv")
    File.mkdir_p!(priv)
    File.write!(Path.join(priv, "data"), :binary.copy(<<0, 255>>, 4_500_000))

    assert {:ok, %{loaded: ["Elixir.Counter"]}} =
             Kettlecorn.reload(vm, replacement, timeout: :infinity)

    assert value(vm, "Counter.version()") == 2
  end

  test "soft purging refuses to replace code a process still runs", %{tmp_dir: tmp} do
    {:ok, vm} = Kettlecorn.start_link(TestRuntime.opts(app: version(tmp, 1)))
    assert value(vm, "Process.register(spawn(&Counter.wait/0), :waiter)")

    # The waiter keeps running version 1, which becomes old code.
    assert {:ok, _} = Kettlecorn.reload(vm, version(tmp, 2))
    v3 = version(tmp, 3)
    assert {:error, {:old_code_in_use, ["Elixir.Counter"]}} = Kettlecorn.reload(vm, v3)
    assert value(vm, "Counter.version()") == 2

    assert {:ok, %{loaded: ["Elixir.Counter"]}} = Kettlecorn.reload(vm, v3, purge: :hard)
    assert value(vm, "{Counter.version(), Process.whereis(:waiter)}") == {3, nil}
  end

  test "converts the state of named processes", %{tmp_dir: tmp} do
    {:ok, vm} = Kettlecorn.start_link(TestRuntime.opts(app: store(tmp, "v1", "state", "")))
    assert {:ok, _} = Kettlecorn.eval(vm, "GenServer.start(Store, 1, name: :store)")

    v2 =
      store(tmp, "v2", "{:v2, state.count}", """
      def code_change(vsn, count, []) when is_integer(vsn), do: {:ok, %{count: count}}
      """)

    assert {:error, {:no_process, ["missing"]}} =
             Kettlecorn.reload(vm, v2, code_change: [:store, :missing])

    assert {:ok, %{loaded: ["Elixir.Store"], migrated: ["store"]}} =
             Kettlecorn.reload(vm, v2, code_change: [:store])

    assert value(vm, "GenServer.call(:store, :get)") == {:v2, 1}
    assert {:ok, %{loaded: [], migrated: []}} = Kettlecorn.reload(vm, v2, code_change: [:store])

    v3 = store(tmp, "v3", "{:v3, state.count}", "def code_change(_, _, _), do: {:error, :no}")

    assert {:error, {:code_change_failed, ["store"]}} =
             Kettlecorn.reload(vm, v3, code_change: [:store])

    assert value(vm, "GenServer.call(:store, :get)") == {:v3, 1}

    assert {:error, {:code_change_failed, ["store"]}} =
             Kettlecorn.reload(vm, v3, code_change: [:store])

    v4 =
      store(tmp, "v4", "{:v4, state.count}", """
      def code_change(_, state, []), do: (Process.sleep(6_000); {:ok, %{count: state.count + 1}})
      """)

    assert {:error, {:code_change_failed, ["store"]}} =
             Kettlecorn.reload(vm, v4, code_change: [:store])

    assert value(vm, """
           :ok = GenServer.stop(:store)
           {:ok, _} = GenServer.start(Store, %{count: 1}, name: :store)
           :ok
           """) == :ok

    assert {:ok, %{migrated: ["store"]}} = Kettlecorn.reload(vm, v4, code_change: [:store])
    assert value(vm, "GenServer.call(:store, :get)") == {:v4, 2}
  end

  test "migration cannot load a module omitted from the replacement", %{tmp_dir: tmp} do
    original = store(tmp, "old", "state", "", "defmodule OldModule do end")
    {:ok, vm} = Kettlecorn.start_link(TestRuntime.opts(app: original))
    assert {:ok, _} = Kettlecorn.eval(vm, "GenServer.start(Store, nil, name: :store)")

    replacement =
      store(tmp, "new", "state", """
      def code_change(_, _, []), do: {:ok, Code.ensure_loaded?(OldModule)}
      """)

    assert {:ok, %{removed: ["Elixir.OldModule"]}} =
             Kettlecorn.reload(vm, replacement, code_change: [:store])

    assert value(vm, "GenServer.call(:store, :get)") == false
  end

  test "reloads a preloaded module after its BEAM is overwritten", %{tmp_dir: tmp} do
    {:ok, vm} = Kettlecorn.start_link(TestRuntime.opts(app: version(tmp, 1), preload: :strict))
    v2 = version(tmp, 2)
    beam = File.read!(Path.join(v2, "lib/counter/ebin/Elixir.Counter.beam"))

    assert {:ok, %{"value" => :ok}} =
             Kettlecorn.eval(
               vm,
               ~S|File.write!("/app/lib/counter/ebin/Elixir.Counter.beam", beam)|,
               binding: %{"beam" => beam}
             )

    assert value(vm, "Counter.version()") == 1
    assert {:ok, %{loaded: ["Elixir.Counter"]}} = Kettlecorn.reload(vm, v2)
    assert value(vm, "Counter.version()") == 2
  end

  test "reloads the original BEAM after a different file was loaded lazily", %{tmp_dir: tmp} do
    original = version(tmp, 1)
    replacement = version(tmp, 2)
    beam = File.read!(Path.join(replacement, "lib/counter/ebin/Elixir.Counter.beam"))
    {:ok, vm} = Kettlecorn.start_link(TestRuntime.opts(app: original, preload: false))
    assert value(vm, ":code.is_loaded(Counter)") == false

    assert {:ok, %{"value" => :ok}} =
             Kettlecorn.eval(
               vm,
               ~S|File.write!("/app/lib/counter/ebin/Elixir.Counter.beam", beam)|,
               binding: %{"beam" => beam}
             )

    assert value(vm, "Counter.version()") == 2
    assert {:ok, %{loaded: ["Elixir.Counter"]}} = Kettlecorn.reload(vm, original)
    assert value(vm, "Counter.version()") == 1
  end

  test "removes a loaded module whose BEAM file was deleted", %{tmp_dir: tmp} do
    original = version(tmp, 1, "defmodule Counter.Extra do\n  def hi, do: :hi\nend")
    {:ok, vm} = Kettlecorn.start_link(TestRuntime.opts(app: original))
    assert value(vm, "Counter.Extra.hi()") == :hi
    assert value(vm, ~S|File.rm!("/app/lib/counter/ebin/Elixir.Counter.Extra.beam")|) == :ok

    assert {:ok, %{removed: ["Elixir.Counter.Extra"]}} = Kettlecorn.reload(vm, version(tmp, 2))
    assert value(vm, ":code.is_loaded(Counter.Extra)") == false
  end

  test "a failed resume blocks another migration of the same process", %{tmp_dir: tmp} do
    {:ok, vm} = Kettlecorn.start_link(TestRuntime.opts(app: store(tmp, "v1", "state", "")))
    assert {:ok, _} = Kettlecorn.eval(vm, "GenServer.start(Store, 1, name: :store)")

    v2 =
      store(tmp, "v2", "state", """
      def code_change(_, _, []), do: Process.sleep(:infinity)
      """)

    assert {:error, {:not_resumed, ["store"]}} =
             Kettlecorn.reload(vm, v2, code_change: [:store])

    assert {:error, {:not_resumed, ["store"]}} =
             Kettlecorn.reload(vm, v2, code_change: [:store])
  end

  test "the VM stops when the reloader dies during migration", %{tmp_dir: tmp} do
    {:ok, vm} = Kettlecorn.start_link(TestRuntime.opts(app: store(tmp, "v1", "state", "")))
    Process.unlink(vm)
    monitor = Process.monitor(vm)
    assert {:ok, _} = Kettlecorn.eval(vm, "GenServer.start(Store, 1, name: :store)")

    v2 =
      store(tmp, "v2", "state", """
      def code_change(_, _, []) do
        Process.exit(Process.whereis(:kettlecorn_reloader), :kill)
        Process.sleep(:infinity)
      end
      """)

    assert {:error, _} = Kettlecorn.reload(vm, v2, code_change: [:store])

    assert_receive {:DOWN, ^monitor, :process, ^vm,
                    {:shutdown, {:vm_down, {:exit_status, 1, _}}}},
                   5_000
  end

  test "reloads a module replaced from another path within its application", %{tmp_dir: tmp} do
    {:ok, vm} = Kettlecorn.start_link(TestRuntime.opts(app: version(tmp, 1)))
    v2 = version(tmp, 2)
    assert {:ok, %{loaded: ["Elixir.Counter"]}} = Kettlecorn.reload(vm, v2)
    v3 = version(tmp, 3)
    beam = File.read!(Path.join(v3, "lib/counter/ebin/Elixir.Counter.beam"))

    assert {:ok, %{"value" => true}} =
             Kettlecorn.eval(
               vm,
               """
               ebin = "/app/reloads/alternate/counter/ebin"
               File.mkdir_p!(ebin)
               alternate = Path.join(ebin, "Elixir.Counter")
               File.write!(alternate <> ".beam", beam)
               :code.soft_purge(Counter)
               match?({:module, Counter}, :code.load_abs(String.to_charlist(alternate)))
               """,
               binding: %{"beam" => beam}
             )

    assert value(vm, "Counter.version()") == 3
    assert {:ok, %{loaded: ["Elixir.Counter"]}} = Kettlecorn.reload(vm, v2)
    assert value(vm, "Counter.version()") == 2
  end

  test "moves a byte-identical module to another application", %{tmp_dir: tmp} do
    {:ok, vm} = Kettlecorn.start_link(TestRuntime.opts(app: version(tmp, 1)))
    replacement = version(tmp, 2)
    assert {:ok, %{loaded: ["Elixir.Counter"]}} = Kettlecorn.reload(vm, replacement)

    old_app = Path.join(replacement, "lib/counter")
    new_ebin = Path.join(replacement, "lib/moved/ebin")
    File.mkdir_p!(new_ebin)
    File.write!(Path.join(new_ebin, "moved.app"), "{application,moved,[]}.")

    File.rename!(
      Path.join(old_app, "ebin/Elixir.Counter.beam"),
      Path.join(new_ebin, "Elixir.Counter.beam")
    )

    assert {:ok, %{loaded: ["Elixir.Counter"], removed: []}} = Kettlecorn.reload(vm, replacement)

    File.rm_rf!(old_app)
    assert {:ok, %{loaded: [], unchanged: 1}} = Kettlecorn.reload(vm, replacement)
    assert value(vm, "Counter.version()") == 2
  end

  test "reloads an attribute-only BEAM change", %{tmp_dir: tmp} do
    build = fn vsn ->
      compile(tmp, "vsn-#{vsn}", """
      defmodule Counter do
        @vsn #{vsn}
        def value, do: :same
      end
      """)
    end

    {:ok, vm} = Kettlecorn.start_link(TestRuntime.opts(app: build.(1)))
    assert {:ok, %{loaded: ["Elixir.Counter"]}} = Kettlecorn.reload(vm, build.(2))
    assert {:ok, %{loaded: ["Elixir.Counter"], unchanged: 0}} = Kettlecorn.reload(vm, build.(3))
    assert value(vm, "Counter.module_info(:attributes)[:vsn]") == [3]
  end

  test "launcher preflight preserves reload reasons and names", %{tmp_dir: tmp} do
    {:ok, vm} = Kettlecorn.start_link(TestRuntime.opts())
    bundle = version(tmp, 1)

    protected = Path.join(bundle, "lib/stdlib/ebin")
    File.mkdir_p!(protected)
    File.write!(Path.join(protected, "stdlib.app"), "{application,stdlib,[]}.")

    assert {:error, {:protected_application, ["stdlib"]}} = Kettlecorn.reload(vm, bundle)

    File.rm_rf!(Path.dirname(protected))
    File.write!(Path.join(bundle, "lib/counter/ebin/Elixir.String.beam"), "invalid BEAM")

    assert {:error, {:module_conflict, ["Elixir.String"]}} = Kettlecorn.reload(vm, bundle)
  end

  test "refuses a bundle for another runtime", %{tmp_dir: tmp} do
    {:ok, vm} = Kettlecorn.start_link(TestRuntime.opts())
    bundle = Path.join(tmp, "other")
    File.mkdir_p!(Path.join(bundle, "lib/other/ebin"))
    File.write!(Path.join(bundle, "kettlecorn.json"), ~s({"protocol": 0}))

    assert {:error, :incompatible_bundle} = Kettlecorn.reload(vm, bundle)
    assert {:error, message} = Kettlecorn.reload(vm, Path.join(tmp, "missing"))
    assert message =~ "not an application bundle"
  end
end
