defmodule Kettlecorn.SourceTest do
  # Compiler VMs are CPU-heavy: running them beside the async TLS tests makes
  # those exceed their evaluation timeouts.
  use ExUnit.Case, async: false
  alias Kettlecorn.Source

  @moduletag :tmp_dir
  @moduletag :integration

  defp opts(tmp, extra),
    do: Keyword.merge([runtime: TestRuntime.runtime(), cache: false], extra) |> put_out(tmp)

  defp put_out(opts, tmp), do: Keyword.update!(opts, :out, &Path.join(tmp, &1))

  test "compiles sources, publishes the bundle, and composes it with another", %{tmp_dir: tmp} do
    helper = %{"lib/helper.ex" => "defmodule Helper do\n  defmacro number, do: 40\nend\n"}

    assert {:ok, %{dir: helper_dir, digest: helper_digest, diagnostics: []}} =
             Source.compile(helper, opts(tmp, app: :helper, out: "helper"))

    assert helper_digest =~ ~r/\A[0-9a-f]{64}\z/

    plugin = %{
      "lib/plugin.ex" => """
      defmodule Plugin.Application do
        use Application
        require Helper
        def start(_type, []), do: Agent.start_link(fn -> Helper.number() + 2 end, name: Plugin)
      end
      """
    }

    assert {:ok, %{dir: plugin_dir}} =
             Source.compile(
               plugin,
               opts(tmp,
                 app: "plugin",
                 out: "plugin",
                 mod: Plugin.Application,
                 applications: [:kernel, :stdlib, :elixir, :helper],
                 deps: [helper_dir]
               )
             )

    {:ok, vm} = Kettlecorn.start_link(TestRuntime.opts(app: plugin_dir))
    assert {:ok, %{"value" => 42}} = Kettlecorn.eval(vm, "Agent.get(Plugin, & &1)")
    Kettlecorn.stop(vm)

    assert {:ok, %{dir: combined, digest: _}} =
             Source.compose([plugin_dir, helper_dir],
               runtime: TestRuntime.runtime(),
               out: Path.join(tmp, "combined")
             )

    {:ok, vm} = Kettlecorn.start_link(TestRuntime.opts(app: combined))
    assert {:ok, %{"value" => 42}} = Kettlecorn.eval(vm, "Agent.get(Plugin, & &1)")
    Kettlecorn.stop(vm)
  end

  test "reports the calls of the stripped modules", %{tmp_dir: tmp} do
    program = %{
      "lib/program.ex" => """
      defmodule Program do
        def run, do: {DateTime.utc_now(), [&Code.eval_string/1]}
      end
      """
    }

    assert {:ok, %{dir: dir, calls: calls}} =
             Source.compile(program, opts(tmp, app: :program, out: "program", calls: true))

    assert [%{application: "program", modules: [%{module: "Elixir.Program"} = module]}] = calls

    assert %{module: "Elixir.DateTime", function: "utc_now", arity: 0, lines: [2]} in module.imports
    assert [%{module: "Elixir.Code", function: "eval_string", arity: 1, lines: [2]}] = module.funs
    assert {:ok, ^calls} = Source.calls(dir, runtime: TestRuntime.runtime())
  end

  test "returns compiler diagnostics and launcher errors", %{tmp_dir: tmp} do
    broken = %{"lib/broken.ex" => "defmodule Broken do\n  def broken(, do: :ok\nend\n"}

    assert {:error, {:compile, diagnostics}} =
             Source.compile(broken, opts(tmp, app: :broken, out: "broken"))

    assert Enum.any?(
             diagnostics,
             &match?(%{severity: :error, file: "lib/broken.ex", line: 2}, &1)
           )

    refute File.exists?(Path.join(tmp, "broken"))

    runaway = %{
      "lib/runaway.ex" =>
        "defmodule Runaway do\n  Stream.repeatedly(fn -> :ok end) |> Stream.run()\nend\n"
    }

    assert {:error, message} =
             Source.compile(
               runaway,
               opts(tmp, app: :runaway, out: "runaway", max_fuel: 1_000_000)
             )

    assert message =~ "fuel"
    assert File.ls!(tmp) == []
  end
end
