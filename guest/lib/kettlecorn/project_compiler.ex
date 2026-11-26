defmodule Kettlecorn.ProjectCompiler do
  @moduledoc false
  # Compiles a Mix project and the Hex packages its lock pins with Mix, in the
  # prod environment. In "packages" mode it compiles only the packages and writes each one's build
  # directory to output/<app>. In "project" mode it copies the package builds in
  # restore/ to Mix's build path, where Mix keeps those whose lock entry and
  # Elixir version still match, compiles, and writes the build as a bundle in
  # output/: lib/<app>/{ebin,priv}, app, and sys.config. The project's and the
  # packages' code runs here.

  @workspace "/project"
  @sources @workspace <> "/src"
  @deps @workspace <> "/deps"
  @output @workspace <> "/output"
  @restore @workspace <> "/restore"

  defmodule SCM do
    @moduledoc false
    # Treat staged Hex packages as fetchable so Mix can reuse dependency builds
    # when their recorded Elixir version, SCM, and lock entry match.
    @behaviour Mix.SCM

    @impl true
    def fetchable?, do: true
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
      request = @workspace |> Path.join("request.json") |> File.read!() |> JSON.decode!()

    mode = Map.get(request, "mode", "project")

    Enum.each(packages, &unpack/1)

    System.put_env(%{
      "MIX_ENV" => "prod",
      "MIX_OS_CONCURRENCY_LOCK" => "0",
      "MIX_HOME" => "/tmp/mix"
    })

    File.cd!(@sources)

    report =
      case compile(mode) do
        {:ok, diagnostics} ->
          write(mode)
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

  defp compile(mode) do
    Mix.start()
    Mix.SCM.append(SCM)
    Code.compile_file("mix.exs")
    Mix.Task.run("loadconfig")

    case mode do
      "packages" ->
        Mix.Task.run("deps.loadpaths")
        {:ok, []}

      "project" ->
        restore()
        project()
    end
  rescue
    error ->
      {:error, [Kettlecorn.Compiler.diagnostic(:error, nil, nil, Exception.message(error))]}
  end

  defp project do
    case Mix.Task.run("compile", ["--no-protocol-consolidation", "--return-errors"]) do
      {:error, diagnostics} -> {:error, Enum.map(diagnostics, &diagnostic/1)}
      {_status, diagnostics} -> {:ok, Enum.map(diagnostics, &diagnostic/1)}
    end
  end

  defp diagnostic(%{severity: severity, file: file, position: position, message: message}) do
    severity = if severity == :error, do: :error, else: :warning
    Kettlecorn.Compiler.diagnostic(severity, file, position, message, @sources)
  end

  # Mix checks its build path for dependency manifests before compiling packages.
  defp restore do
    lib = Path.join(Mix.Project.build_path(), "lib")

    apps = if File.dir?(@restore), do: File.ls!(@restore), else: []
    for app <- apps, do: copy(Path.join(@restore, app), Path.join(lib, app))
  end

  defp write("packages") do
    File.mkdir_p!(@output)

    for {app, dir} <- built(Map.keys(Mix.Project.deps_paths())),
        do: copy(dir, Path.join(@output, app))
  end

  defp write("project") do
    project = Mix.Project.config()[:app]

    for {app, dir} <- built([project | Map.keys(Mix.Project.deps_paths())]) do
      copy(Path.join(dir, "ebin"), Path.join([@output, "lib", app, "ebin"]))
      priv = Path.join(dir, "priv")
      if File.dir?(priv), do: copy(priv, Path.join([@output, "lib", app, "priv"]))
    end

    File.write!(Path.join(@output, "app"), Atom.to_string(project))
    File.write!(Path.join(@output, "sys.config"), sys_config())
  end

  # The build directories of `apps` that have an ebin. A restored build of a
  # package the project no longer uses is left out.
  defp built(apps) do
    lib = Path.join(Mix.Project.build_path(), "lib")

    for app <- apps,
        app = Atom.to_string(app),
        dir = Path.join(lib, app),
        File.dir?(Path.join(dir, "ebin")),
        do: {app, dir}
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
