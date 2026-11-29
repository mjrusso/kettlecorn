defmodule Kettlecorn.ProjectCompiler do
  @moduledoc false
  # Keep evaluation of mix.exs and project configuration in this guest.
  # The registry guest has HTTP access and receives requirements as data.

  alias Kettlecorn.{Diagnostic, Job}
  alias Kettlecorn.ProjectCompiler.SCM

  @workspace "/project"
  @sources @workspace <> "/src"
  @deps @workspace <> "/deps"
  @output @workspace <> "/output"
  @restore @workspace <> "/restore"

  def run, do: Job.run(@workspace, &build/1)

  defp build(%{"packages" => packages, "mode" => mode}) do
    SCM.stage(packages)
    Enum.each(packages, &unpack/1)

    System.put_env(%{
      "MIX_ENV" => "prod",
      "MIX_OS_CONCURRENCY_LOCK" => "0",
      "MIX_HOME" => "/tmp/mix"
    })

    File.cd!(@sources)

    Mix.start()
    Mix.SCM.append(SCM)
    Code.compile_file("mix.exs")
    config = Mix.Task.run("loadconfig")

    report(mode, config)
  rescue
    error ->
      message = Exception.message(error)

      false
      |> Job.compilation([Diagnostic.new(@sources, :error, nil, nil, message)])
      |> Map.put(:error, message)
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

  defp report("requirements", _config) do
    File.mkdir_p!(@output)
    requirements = requirements()
    File.write!(Path.join(@output, "requirements.json"), JSON.encode!(requirements))
    Map.put(Job.compilation(true), :requirements, requirements)
  end

  defp report("packages", _config) do
    SCM.validate_locks!()
    Mix.Task.run("deps.loadpaths")
    File.mkdir_p!(@output)

    for {app, dir} <- built(Map.keys(Mix.Project.deps_paths())),
        do: copy(dir, Path.join(@output, app))

    Job.compilation(true)
  end

  defp report("project", config) do
    restore()
    SCM.validate_locks!()

    case Mix.Task.run("compile", ["--no-protocol-consolidation", "--return-errors"]) do
      {:error, diagnostics} ->
        Job.compilation(false, Enum.map(diagnostics, &Diagnostic.from(@sources, &1)))

      {_status, diagnostics} ->
        write_project(config)
        Job.compilation(true, Enum.map(diagnostics, &Diagnostic.from(@sources, &1)))
    end
  end

  defp requirements do
    for dependency <- Mix.Project.config()[:deps] || [],
        {app, requirement, options} = normalize(dependency),
        selected?(options[:only], Mix.env()) and selected?(options[:targets], Mix.target()) do
      %{
        app: app,
        package: SCM.hex_name(app, options),
        requirement: requirement || ">= 0.0.0",
        override: options[:override] == true
      }
    end
  end

  defp selected?(nil, _value), do: true
  defp selected?(values, value), do: value in List.wrap(values)

  defp normalize({app, options}) when is_list(options), do: {app, nil, options}
  defp normalize({app, requirement}), do: {app, requirement, []}
  defp normalize({app, requirement, options}), do: {app, requirement, options}

  # Mix checks its build path for dependency manifests before compiling packages.
  defp restore do
    lib = Path.join(Mix.Project.build_path(), "lib")

    apps = if File.dir?(@restore), do: File.ls!(@restore), else: []
    for app <- apps, do: copy(Path.join(@restore, app), Path.join(lib, app))
  end

  defp write_project(config) do
    project = Mix.Project.config()[:app]

    for {app, dir} <- built([project | Map.keys(Mix.Project.deps_paths())]) do
      copy(Path.join(dir, "ebin"), Path.join([@output, "lib", app, "ebin"]))
      priv = Path.join(dir, "priv")
      if File.dir?(priv), do: copy(priv, Path.join([@output, "lib", app, "priv"]))
    end

    File.write!(Path.join(@output, "app"), Atom.to_string(project))
    sys_config = :io_lib.format(~c"~tp.~n", [config]) |> IO.chardata_to_string()
    File.write!(Path.join(@output, "sys.config"), sys_config)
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
end
