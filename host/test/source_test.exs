defmodule Kettlecorn.SourceTest do
  # Compiler VMs are CPU-heavy: running them beside the async TLS tests makes
  # those exceed their evaluation timeouts.
  use ExUnit.Case, async: false
  alias Kettlecorn.{Runtime, Source}
  alias Kettlecorn.Source.Report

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

    assert [
             %{
               application: "program",
               resource: %{applications: ["kernel", "stdlib", "elixir"], start_module: :absent},
               modules: [%{module: "Elixir.Program"} = module]
             }
           ] = calls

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

    assert [_once] = :binary.matches(message, "compiler VM ran out of fuel")
    assert File.ls!(tmp) == []
  end

  test "launcher argument errors are returned as reports", %{tmp_dir: tmp} do
    runtime = Runtime.load!(TestRuntime.runtime())

    assert {:ok, {output, status}} =
             Runtime.request(runtime, "calls", %{}, tmp, ["--unknown-option"])

    assert status == 2
    assert {:error, message} = Runtime.Report.decode(output, status, &Report.inspected/1)
    assert message =~ "unexpected argument '--unknown-option'"
  end

  test "launcher lock requests reject compile options", %{tmp_dir: tmp} do
    runtime = Runtime.load!(TestRuntime.runtime())

    assert {:ok, {output, 1}} =
             Runtime.request(runtime, "lock-project", %{
               project: tmp,
               options: %{calls: true}
             })

    assert {:error, message} =
             Runtime.Report.decode(output, 1, &Report.locked/1)

    assert message =~ "unknown field `calls`"
  end

  test "returns a diagnostic when a guest cannot encode its report", %{tmp_dir: tmp} do
    File.write!(Path.join(tmp, "mix.exs"), "raise RuntimeError, <<255>>")
    out = Path.join(tmp, "bundle")

    assert {:error, {:compile, [%{message: "the guest could not encode its report"}]}} =
             Source.compile_project(tmp,
               runtime: TestRuntime.runtime(),
               out: out,
               cache: false
             )

    refute File.exists?(out)
  end

  test "uses the same configuration for compilation and boot", %{tmp_dir: tmp} do
    for name <- ["config.exs", "custom.exs"] do
      project = Path.join(tmp, Path.rootname(name))
      File.mkdir_p!(Path.join(project, "config"))
      File.mkdir_p!(Path.join(project, "lib"))

      File.write!(Path.join(project, "mix.exs"), """
      defmodule Configured.MixProject do
        use Mix.Project
        def project, do: [app: :configured, version: "0.1.0", config_path: "config/#{name}"]
      end
      """)

      File.write!(Path.join([project, "config", name]), """
      import Config
      false = File.exists?("config/evaluated")
      File.write!("config/evaluated", "")
      config :configured, value: 42
      """)

      File.write!(Path.join(project, "lib/configured.ex"), """
      defmodule Configured do
        @value Application.compile_env!(:configured, :value)
        def value, do: {@value, Application.fetch_env!(:configured, :value)}
      end
      """)

      assert {:ok, %{dir: dir}} =
               Source.compile_project(project, opts(tmp, out: "#{name}.bundle"))

      {:ok, vm} = Kettlecorn.start_link(TestRuntime.opts(app: dir))
      assert {:ok, %{"value" => {42, 42}}} = Kettlecorn.eval(vm, "Configured.value()")
      Kettlecorn.stop(vm)
    end
  end

  # A Hex tarball: an uncompressed tar of VERSION, metadata.config, and
  # contents.tar.gz. The compiler reads only the contents.
  defp hex_tarball(tmp, files) do
    contents = tar(Path.join(tmp, "contents.tar.gz"), files, [:compressed])
    tar(Path.join(tmp, "package.tar"), [{"VERSION", "3"}, {"contents.tar.gz", contents}], [])
  end

  defp tar(path, files, options) do
    entries = for {name, data} <- files, do: {String.to_charlist(name), data}
    :ok = :erl_tar.create(String.to_charlist(path), entries, options)
    File.read!(path)
  end

  test "compiles a Mix project and the package its lock pins", %{tmp_dir: tmp} do
    packages = Path.join(tmp, "packages")
    File.mkdir_p!(packages)

    tarball =
      hex_tarball(tmp, [
        {"mix.exs",
         "defmodule Counting.MixProject do\n  use Mix.Project\n" <>
           "  def project, do: [app: :counting, version: \"1.0.0\"]\nend\n"},
        {"lib/counting.ex", "defmodule Counting do\n  def twice(n), do: n * 2\nend\n"}
      ])

    File.write!(Path.join(packages, "counting-1.0.0.tar"), tarball)
    checksum = Base.encode16(:crypto.hash(:sha256, tarball), case: :lower)

    project = Path.join(tmp, "project")
    File.mkdir_p!(Path.join(project, "lib"))

    File.write!(Path.join(project, "mix.exs"), """
    defmodule Doubler.MixProject do
      use Mix.Project
      def project, do: [app: :doubler, version: "0.1.0", deps: [{:counting, "~> 1.0"}]]
    end
    """)

    File.write!(Path.join(project, "mix.lock"), """
    %{
      "counting": {:hex, :counting, "1.0.0", "#{checksum}", [:mix], [], "hexpm", "#{checksum}"},
      "other": {:hex, :counting, "1.0.0", "#{checksum}", [:mix], [], "hexpm", "#{checksum}"}
    }
    """)

    File.write!(
      Path.join(project, "lib/doubler.ex"),
      "defmodule Doubler do\n  def run, do: Counting.twice(21)\nend\n"
    )

    options =
      opts(tmp,
        out: "bundle",
        calls: true,
        packages: false,
        package_dir: packages,
        download: false
      )

    assert {:ok, %{dir: dir, calls: calls}} = Source.compile_project(project, options)
    assert Enum.map(calls, & &1.application) == ["counting", "doubler"]

    {:ok, vm} = Kettlecorn.start_link(TestRuntime.opts(app: dir))
    assert {:ok, %{"value" => 42}} = Kettlecorn.eval(vm, "Doubler.run()")
    Kettlecorn.stop(vm)

    File.rm!(Path.join(packages, "counting-1.0.0.tar"))

    assert {:error, {:compile, [%{file: "mix.lock", message: message}]}} =
             Source.compile_project(project, options)

    assert message =~ "counting 1.0.0"
  end

  test "lock_project refuses dependencies other than Hex packages", %{tmp_dir: tmp} do
    File.write!(Path.join(tmp, "mix.exs"), """
    defmodule Locked.MixProject do
      use Mix.Project
      def project, do: [app: :locked, version: "0.1.0", deps: [{:plug, path: "../plug"}]]
    end
    """)

    assert {:error, {:compile, [%{message: message}]}} =
             Source.lock_project(tmp, runtime: TestRuntime.runtime())

    assert message =~ "path dependency"
  end
end
