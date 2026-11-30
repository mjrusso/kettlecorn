defmodule Kettlecorn.ReloadTest do
  # Compiles bundles in disposable guests, which are CPU-heavy.
  use ExUnit.Case, async: false

  import TestRuntime, only: [value: 2]

  @moduletag :tmp_dir
  @moduletag :integration

  setup_all do
    name =
      "kettlecorn-reload-" <> Base.url_encode64(:crypto.strong_rand_bytes(12), padding: false)

    cache = Path.join(System.tmp_dir!(), name)
    File.mkdir!(cache)
    File.chmod!(cache, 0o700)
    on_exit(fn -> File.rm_rf!(cache) end)
    [cache: cache]
  end

  defp version(context, n, extra \\ "") do
    compile(context, "v#{n}", """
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

  defp compile(%{tmp_dir: tmp, cache: cache}, name, source) do
    {:ok, %{dir: dir}} =
      Kettlecorn.Source.compile(%{"lib/counter.ex" => source},
        app: :counter,
        out: Path.join(tmp, name),
        runtime: TestRuntime.runtime(),
        cache: cache
      )

    dir
  end

  defp store(context, name, get, code_change, extra \\ "") do
    compile(context, name, """
    defmodule Store do
      use GenServer
      def init(state), do: {:ok, state}
      def handle_call(:get, _from, state), do: {:reply, #{get}, state}
      #{code_change}
    end
    #{extra}
    """)
  end

  test "replaces, adds, and removes modules in a running VM", context do
    vm = TestRuntime.start_vm(app: version(context, 1), preload: :strict)
    assert value(vm, "Counter.version()") == 1

    v2 = version(context, 2, "defmodule Counter.Extra do\n  def hi, do: :hi\nend")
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

    v3 = version(context, 3)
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

  test "reloads a bundle larger than the embedded Rust frame limit", context do
    vm = TestRuntime.start_vm(app: version(context, 1))
    replacement = version(context, 2)
    priv = Path.join(replacement, "lib/counter/priv")
    File.mkdir_p!(priv)
    File.write!(Path.join(priv, "data"), :binary.copy(<<0, 255>>, 4_500_000))

    assert {:ok, %{loaded: ["Elixir.Counter"]}} =
             Kettlecorn.reload(vm, replacement, timeout: :infinity)

    assert value(vm, "Counter.version()") == 2
  end

  test "soft purging refuses to replace code a process still runs", context do
    vm = TestRuntime.start_vm(app: version(context, 1))
    assert value(vm, "Process.register(spawn(&Counter.wait/0), :waiter)")

    # The waiter keeps running version 1, which becomes old code.
    assert {:ok, _} = Kettlecorn.reload(vm, version(context, 2))
    v3 = version(context, 3)
    assert {:error, {:old_code_in_use, ["Elixir.Counter"]}} = Kettlecorn.reload(vm, v3)
    assert value(vm, "Counter.version()") == 2

    assert {:ok, %{loaded: ["Elixir.Counter"]}} = Kettlecorn.reload(vm, v3, purge: :hard)
    assert value(vm, "{Counter.version(), Process.whereis(:waiter)}") == {3, nil}
  end

  test "converts the state of named processes", context do
    vm = TestRuntime.start_vm(app: store(context, "v1", "state", ""))
    assert {:ok, _} = Kettlecorn.eval(vm, "GenServer.start(Store, 1, name: :store)")

    v2 =
      store(context, "v2", "{:v2, state.count}", """
      def code_change(vsn, count, []) when is_integer(vsn), do: {:ok, %{count: count}}
      """)

    assert {:error, {:no_process, ["missing"]}} =
             Kettlecorn.reload(vm, v2, code_change: [:store, :missing])

    assert {:ok, %{loaded: ["Elixir.Store"], migrated: ["store"]}} =
             Kettlecorn.reload(vm, v2, code_change: [:store])

    assert value(vm, "GenServer.call(:store, :get)") == {:v2, 1}
    assert {:ok, %{loaded: [], migrated: []}} = Kettlecorn.reload(vm, v2, code_change: [:store])

    v3 = store(context, "v3", "{:v3, state.count}", "def code_change(_, _, _), do: {:error, :no}")

    assert {:error, {:code_change_failed, ["store"]}} =
             Kettlecorn.reload(vm, v3, code_change: [:store])

    assert value(vm, "GenServer.call(:store, :get)") == {:v3, 1}

    assert {:error, {:code_change_failed, ["store"]}} =
             Kettlecorn.reload(vm, v3, code_change: [:store])

    v4 =
      store(context, "v4", "{:v4, state.count}", """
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

  test "migration cannot load a module omitted from the replacement", context do
    original = store(context, "old", "state", "", "defmodule OldModule do end")
    vm = TestRuntime.start_vm(app: original)
    assert {:ok, _} = Kettlecorn.eval(vm, "GenServer.start(Store, nil, name: :store)")

    replacement =
      store(context, "new", "state", """
      def code_change(_, _, []), do: {:ok, Code.ensure_loaded?(OldModule)}
      """)

    assert {:ok, %{removed: ["Elixir.OldModule"]}} =
             Kettlecorn.reload(vm, replacement, code_change: [:store])

    assert value(vm, "GenServer.call(:store, :get)") == false
  end

  test "migrates named processes when the only change is a removal", %{tmp_dir: tmp} = context do
    original =
      store(
        context,
        "original",
        "state",
        "def code_change(_, state, []), do: {:ok, state + 1}",
        "defmodule Omitted do end"
      )

    vm = TestRuntime.start_vm(app: original)
    assert {:ok, %{loaded: loaded}} = Kettlecorn.reload(vm, original)
    assert "Elixir.Store" in loaded
    assert {:ok, _} = Kettlecorn.eval(vm, "GenServer.start(Store, 0, name: :store)")

    replacement = Path.join(tmp, "replacement")
    {:ok, original_path} = Kettlecorn.Dir.resolve(original)
    File.cp_r!(original_path, replacement)
    File.rm!(Path.join(replacement, "lib/counter/ebin/Elixir.Omitted.beam"))

    assert {:ok, %{loaded: [], removed: ["Elixir.Omitted"], migrated: ["store"]}} =
             Kettlecorn.reload(vm, replacement, code_change: [:store])

    assert value(vm, "GenServer.call(:store, :get)") == 1
  end

  test "replaces a runtime library without deleting its original files", context do
    vm = TestRuntime.start_vm()
    assert value(vm, "Code.ensure_loaded?(Req)")
    assert value(vm, "List.to_string(:code.which(Req))") =~ "/lib/req/ebin/"

    replacement = version(context, 1)
    runtime_app = Path.join(TestRuntime.runtime(), "root/lib/req")
    File.cp_r!(runtime_app, Path.join(replacement, "lib/req"))

    assert {:ok, %{loaded: loaded}} = Kettlecorn.reload(vm, replacement)
    assert "Elixir.Req" in loaded

    assert {path, true, false} =
             value(vm, """
             {List.to_string(:code.which(Req)), File.dir?("/lib/req/ebin"),
              ~c"/lib/req/ebin" in :code.get_path()}
             """)

    assert String.starts_with?(path, "/app/reloads/")
  end

  test "reloads a preloaded module after its BEAM is overwritten", context do
    vm = TestRuntime.start_vm(app: version(context, 1), preload: :strict)
    v2 = version(context, 2)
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

  test "reloads the original BEAM after a different file was loaded lazily", context do
    original = version(context, 1)
    replacement = version(context, 2)
    beam = File.read!(Path.join(replacement, "lib/counter/ebin/Elixir.Counter.beam"))
    vm = TestRuntime.start_vm(app: original, preload: false)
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

  test "removes a loaded module whose BEAM file was deleted", context do
    original = version(context, 1, "defmodule Counter.Extra do\n  def hi, do: :hi\nend")
    vm = TestRuntime.start_vm(app: original)
    assert value(vm, "Counter.Extra.hi()") == :hi
    assert value(vm, ~S|File.rm!("/app/lib/counter/ebin/Elixir.Counter.Extra.beam")|) == :ok

    assert {:ok, %{removed: ["Elixir.Counter.Extra"]}} =
             Kettlecorn.reload(vm, version(context, 2))

    assert value(vm, ":code.is_loaded(Counter.Extra)") == false
  end

  test "a failed resume blocks another migration of the same process", context do
    vm = TestRuntime.start_vm(app: store(context, "v1", "state", ""))
    assert {:ok, _} = Kettlecorn.eval(vm, "GenServer.start(Store, 1, name: :store)")

    v2 =
      store(context, "v2", "state", """
      def code_change(_, _, []), do: Process.sleep(:infinity)
      """)

    assert {:error, {:not_resumed, ["store"]}} =
             Kettlecorn.reload(vm, v2, code_change: [:store])

    assert {:error, {:not_resumed, ["store"]}} =
             Kettlecorn.reload(vm, v2, code_change: [:store])
  end

  test "the VM stops when the reloader dies during migration", context do
    vm = TestRuntime.start_vm(app: store(context, "v1", "state", ""))
    Process.unlink(vm)
    monitor = Process.monitor(vm)
    assert {:ok, _} = Kettlecorn.eval(vm, "GenServer.start(Store, 1, name: :store)")

    v2 =
      store(context, "v2", "state", """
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

  test "reloads a module replaced from another path within its application", context do
    vm = TestRuntime.start_vm(app: version(context, 1))
    v2 = version(context, 2)
    assert {:ok, %{loaded: ["Elixir.Counter"]}} = Kettlecorn.reload(vm, v2)
    v3 = version(context, 3)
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

  test "moves a byte-identical module to another application", context do
    vm = TestRuntime.start_vm(app: version(context, 1))
    replacement = version(context, 2)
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

  test "reloads an attribute-only BEAM change", context do
    build = fn vsn ->
      compile(context, "vsn-#{vsn}", """
      defmodule Counter do
        @vsn #{vsn}
        def value, do: :same
      end
      """)
    end

    vm = TestRuntime.start_vm(app: build.(1))
    assert {:ok, %{loaded: ["Elixir.Counter"]}} = Kettlecorn.reload(vm, build.(2))
    assert {:ok, %{loaded: ["Elixir.Counter"], unchanged: 0}} = Kettlecorn.reload(vm, build.(3))
    assert value(vm, "Counter.module_info(:attributes)[:vsn]") == [3]
  end

  test "reload protects runtime tools and live module owners", context do
    vm = TestRuntime.start_vm()
    assert value(vm, ":code.which(Mix)") == :non_existing
    bundle = version(context, 1)
    mix = Path.join(bundle, "lib/mix/ebin")
    File.mkdir_p!(mix)
    File.write!(Path.join(mix, "mix.app"), "{application,mix,[]}.")
    assert_reload_rejection(vm, bundle, {:protected_application, ["mix"]})

    File.rm_rf!(Path.dirname(mix))
    ebin = Path.join(bundle, "lib/counter/ebin")
    mix_beam = Path.join(ebin, "Elixir.Mix.beam")
    File.write!(mix_beam, "invalid BEAM")
    assert_reload_rejection(vm, bundle, {:module_conflict, ["Elixir.Mix"]})

    File.rm!(mix_beam)

    assert {:ok, %{"value" => true}} =
             Kettlecorn.eval(
               vm,
               ~S|match?({:module, Counter}, :code.load_binary(Counter, ~c"/app/lib/another/ebin/Elixir.Counter.beam", beam))|,
               binding: %{"beam" => File.read!(Path.join(ebin, "Elixir.Counter.beam"))}
             )

    assert_reload_rejection(vm, bundle, {:module_conflict, ["Elixir.Counter"]})
  end

  defp assert_reload_rejection(vm, bundle, {reason, names} = expected) do
    assert {:error, ^expected} = Kettlecorn.reload(vm, bundle)

    apps =
      Map.new(File.ls!(Path.join(bundle, "lib")), fn app ->
        ebin = Path.join([bundle, "lib", app, "ebin"])
        {app, Map.new(File.ls!(ebin), &{"ebin/" <> &1, File.read!(Path.join(ebin, &1))})}
      end)

    assert {:ok, {:error, %{"reason" => Atom.to_string(reason), "details" => names}}} ==
             Kettlecorn.call(
               vm,
               "kettlecorn_reloader",
               {:reload, %{"applications" => apps, "purge" => "soft", "code_change" => []}}
             )
  end

  test "refuses a bundle for another runtime", %{tmp_dir: tmp} do
    vm = TestRuntime.start_vm()
    bundle = Path.join(tmp, "other")
    File.mkdir_p!(Path.join(bundle, "lib/other/ebin"))
    File.write!(Path.join(bundle, "kettlecorn.json"), ~s({"protocol": 0}))

    assert {:error, :incompatible_bundle} = Kettlecorn.reload(vm, bundle)
    assert {:error, message} = Kettlecorn.reload(vm, Path.join(tmp, "missing"))
    assert message =~ "not an application bundle"
  end
end
