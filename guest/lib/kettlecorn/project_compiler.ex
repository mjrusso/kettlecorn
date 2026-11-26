defmodule Kettlecorn.ProjectCompiler do
  @moduledoc false
  # Compiles a Mix project and the Hex packages its lock pins with Mix, in the
  # prod environment, and writes the build as a bundle: lib/<app>/{ebin,priv},
  # app, and sys.config. The project's and the packages' code runs here.

  @workspace "/project"
  @sources @workspace <> "/src"
  @deps @workspace <> "/deps"
  @output @workspace <> "/output"

  defmodule SCM do
    @moduledoc false
    # Resolves a dependency without :path or :git to the package unpacked under
    # /project/deps. Dependencies that are absent, such as test-only ones, are
    # reported unavailable when Mix needs them.
    @behaviour Mix.SCM

    @impl true
    def fetchable?, do: false
    @impl true
    def format(_opts), do: "Hex package"
    @impl true
    def format_lock(_opts), do: nil

    @impl true
    def accepts_options(app, opts) do
      if Enum.any?([:path, :git, :github, :in_umbrella], &Keyword.has_key?(opts, &1)),
        do: nil,
        else: Keyword.put(opts, :dest, Path.join("/project/deps", Atom.to_string(app)))
    end

    @impl true
    def checked_out?(opts), do: File.dir?(opts[:dest])
    @impl true
    def lock_status(_opts), do: :ok
    @impl true
    def equal?(opts1, opts2), do: opts1[:dest] == opts2[:dest]
    @impl true
    def managers(_opts), do: []
    @impl true
    def checkout(opts), do: Mix.raise("#{opts[:dest]} is not in mix.lock")
    @impl true
    def update(opts), do: checkout(opts)
  end

  def run do
    {:ok, _apps} = Application.ensure_all_started(:elixir)

    %{"packages" => packages} =
      @workspace |> Path.join("request.json") |> File.read!() |> JSON.decode!()

    Enum.each(packages, &unpack/1)

    System.put_env(%{
      "MIX_ENV" => "prod",
      "MIX_OS_CONCURRENCY_LOCK" => "0",
      "MIX_HOME" => "/tmp/mix"
    })

    File.cd!(@sources)

    report =
      case compile() do
        {:ok, diagnostics} ->
          write_bundle()
          %{ok: true, diagnostics: diagnostics}

        {:error, diagnostics} ->
          %{ok: false, diagnostics: diagnostics}
      end

    File.write!(Path.join(@workspace, "report.json"), JSON.encode!(report))
    :erlang.halt()
  end

  defp unpack(%{"app" => app, "checksum" => checksum}) do
    tarball = File.read!(Path.join([@workspace, "packages", checksum <> ".tar"]))
    ^checksum = Base.encode16(:crypto.hash(:sha256, tarball), case: :lower)
    {:ok, files} = :erl_tar.extract({:binary, tarball}, [:memory])
    {~c"contents.tar.gz", contents} = List.keyfind(files, ~c"contents.tar.gz", 0)
    destination = Path.join(@deps, app)
    File.mkdir_p!(destination)

    :ok =
      :erl_tar.extract({:binary, contents}, [:compressed, cwd: String.to_charlist(destination)])
  end

  defp compile do
    Mix.start()
    Mix.SCM.append(SCM)
    Code.compile_file("mix.exs")
    Mix.Task.run("loadconfig")

    case Mix.Task.run("compile", ["--no-protocol-consolidation", "--return-errors"]) do
      {:error, diagnostics} -> {:error, Enum.map(diagnostics, &diagnostic/1)}
      {_status, diagnostics} -> {:ok, Enum.map(diagnostics, &diagnostic/1)}
    end
  rescue
    error ->
      {:error, [Kettlecorn.Compiler.diagnostic(:error, nil, nil, Exception.message(error))]}
  end

  defp diagnostic(%{severity: severity, file: file, position: position, message: message}) do
    severity = if severity == :error, do: :error, else: :warning
    Kettlecorn.Compiler.diagnostic(severity, file, position, message, @sources)
  end

  defp write_bundle do
    for ebin <- Path.wildcard(Path.join(Mix.Project.build_path(), "lib/*/ebin")) do
      app_dir = Path.dirname(ebin)
      app = Path.join([@output, "lib", Path.basename(app_dir)])
      copy(ebin, Path.join(app, "ebin"))
      priv = Path.join(app_dir, "priv")
      if File.dir?(priv), do: copy(priv, Path.join(app, "priv"))
    end

    File.write!(Path.join(@output, "app"), Atom.to_string(Mix.Project.config()[:app]))
    File.write!(Path.join(@output, "sys.config"), sys_config())
  end

  # Mix links priv into the build; copy the files the links point to.
  defp copy(source, destination) do
    if File.dir?(source) do
      File.mkdir_p!(destination)

      for name <- File.ls!(source),
          do: copy(Path.join(source, name), Path.join(destination, name))
    else
      File.write!(destination, File.read!(source))
    end
  end

  defp sys_config do
    path = "config/config.exs"

    config =
      if File.regular?(path), do: Config.Reader.read!(path, env: :prod, target: :host), else: []

    :io_lib.format(~c"~tp.~n", [config]) |> IO.chardata_to_string()
  end
end
