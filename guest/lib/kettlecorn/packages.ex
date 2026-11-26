defmodule Kettlecorn.Packages do
  @moduledoc false
  # Lists the Hex packages a Mix lock pins, downloads them, or resolves a
  # project's requirements into a new lock. The lock is untrusted: it is parsed
  # as literal data and never evaluated, and this guest runs no package code.

  @workspace "/packages"
  @output @workspace <> "/output"
  @repository "https://repo.hex.pm/tarballs/"

  def run do
    {:ok, _apps} = Application.ensure_all_started(:elixir)
    request = @workspace |> Path.join("request.json") |> File.read!() |> JSON.decode!()

    report =
      try do
        case request do
          %{"action" => "plan"} -> plan(File.read!(Path.join(@workspace, "mix.lock")))
          %{"action" => "download", "packages" => packages} -> download(packages)
          %{"action" => "resolve", "requirements" => requirements} -> resolve(requirements)
        end
      rescue
        error -> %{error: Exception.format(:error, error, __STACKTRACE__)}
      catch
        :throw, {:invalid, message} -> %{error: message}
        :exit, reason -> %{error: Exception.format_exit(reason)}
      end

    File.write!(Path.join(@workspace, "report.json"), JSON.encode!(report))
    :erlang.halt()
  end

  defp plan(lock) do
    %{ok: %{packages: hex_entries(lock)}}
  end

  # The lock's Hex entries. The key is the application name, which differs from
  # the package name for a dependency declared with :hex.
  defp hex_entries(lock) do
    entries =
      case Code.string_to_quoted(lock, existing_atoms_only: false) do
        {:ok, quoted} -> literal(quoted)
        {:error, _} -> throw({:invalid, "mix.lock is not valid Elixir"})
      end

    if !is_map(entries), do: throw({:invalid, "mix.lock must contain a map"})

    for {app, entry} <- Enum.sort(entries),
        is_tuple(entry) and tuple_size(entry) > 0 and elem(entry, 0) == :hex do
      Map.put(package(entry), :app, to_string(app))
    end
  end

  defp package({:hex, name, version, _inner, _managers, deps, "hexpm", checksum})
       when is_atom(name) and is_binary(version) and is_list(deps) and is_binary(checksum) do
    if !String.match?(checksum, ~r/\A[0-9a-f]{64}\z/),
      do: throw({:invalid, "mix.lock has an invalid checksum for #{name}"})

    %{
      name: Atom.to_string(name),
      version: version,
      checksum: checksum,
      children: for({app, _requirement, _options} when is_atom(app) <- deps, do: to_string(app))
    }
  end

  defp package({:hex, name, _version, _inner, _managers, _deps, repo, _checksum}),
    do:
      throw(
        {:invalid,
         "#{inspect(name)} comes from repository #{inspect(repo)}; only hexpm is supported"}
      )

  defp package(entry) when is_tuple(entry) and elem(entry, 0) == :hex,
    do:
      throw(
        {:invalid,
         "#{inspect(elem(entry, 1))} has no outer checksum; run mix deps.get with a current Hex"}
      )

  defp download(packages) do
    for %{"name" => name, "version" => version, "checksum" => checksum} <- packages,
        do: download(name, version, checksum)

    %{ok: %{}}
  end

  defp download(name, version, checksum) do
    tarball = fetch(name, version)

    if hex(:crypto.hash(:sha256, tarball)) != checksum,
      do: throw({:invalid, "#{name} #{version} does not match its checksum"})

    File.mkdir_p!(@output)
    File.write!(Path.join(@output, checksum <> ".tar"), tarball)
    tarball
  end

  # Solves the requirements with Hex's solver over the registry and writes the
  # lock in Mix's format. Keeps the versions an existing lock pins, except those
  # Hex's converger would unlock. Downloads each package to read its build tools.
  defp resolve(requirements) do
    lock = Path.join(@workspace, "mix.lock")
    locked = if File.regular?(lock), do: hex_entries(File.read!(lock)), else: []

    # A project's own optional dependencies are part of its build, so every root
    # is required. Optionality applies to the registry's dependency edges.
    roots =
      for %{"app" => app, "package" => package, "requirement" => requirement} <- requirements do
        %{
          repo: "hexpm",
          name: package,
          constraint: constraint(app, requirement),
          optional: false,
          label: app,
          dependencies: []
        }
      end

    pins =
      for entry <- kept(locked, requirements),
          do: %{
            repo: "hexpm",
            name: entry.name,
            version: Version.parse!(entry.version),
            label: entry.app
          }

    overrides = for %{"app" => app, "override" => true} <- requirements, do: app

    case HexSolver.run(Kettlecorn.Packages.Registry, roots, pins, overrides) do
      {:ok, solution} -> %{ok: %{lock: lock(solution, roots)}}
      {:error, message} -> throw({:invalid, message})
    end
  end

  # HexSolver treats each pin as an exact version for any package in the
  # solution. As Hex does, unlock a dependency whose requirement no longer
  # matches its pin or names another package, and every pin below it.
  defp kept(locked, requirements) do
    by_app = Map.new(locked, &{&1.app, &1})

    stale =
      for %{"app" => app, "package" => package, "requirement" => requirement} <- requirements,
          entry = by_app[app],
          entry != nil,
          entry.name != package or not Version.match?(entry.version, requirement),
          do: app

    unlocked = with_children(stale, by_app, MapSet.new())
    Enum.reject(locked, &MapSet.member?(unlocked, &1.app))
  end

  defp with_children([], _by_app, unlocked), do: unlocked

  defp with_children([app | rest], by_app, unlocked) do
    if MapSet.member?(unlocked, app) do
      with_children(rest, by_app, unlocked)
    else
      children = if entry = by_app[app], do: entry.children, else: []
      with_children(children ++ rest, by_app, MapSet.put(unlocked, app))
    end
  end

  defp lock(solution, roots) do
    releases =
      for {package, {version, "hexpm"}} <- solution do
        version = to_string(version)
        {package, version, Kettlecorn.Packages.Registry.release(package, version)}
      end

    # Each package's application name, as the packages that depend on it name it.
    dependency_apps =
      for {_package, _version, release} <- releases,
          dependency <- release.dependencies,
          into: %{},
          do: {dependency.package, dependency.app}

    apps = Map.merge(dependency_apps, Map.new(roots, &{&1.name, &1.label}))

    lines =
      for {package, version, release} <- releases do
        app = Map.get(apps, package, package)
        entry = entry(package, version, release)
        {app, ~s(  "#{app}": #{inspect(entry, limit: :infinity)},\n)}
      end

    lines = lines |> Enum.sort() |> Enum.map(&elem(&1, 1))
    IO.iodata_to_binary(["%{\n", lines, "}\n"])
  end

  defp entry(package, version, release) do
    checksum = hex(release.outer_checksum)
    tarball = download(package, version, checksum)
    {:ok, %{metadata: metadata}} = :hex_tarball.unpack(tarball, :memory)
    managers = for tool <- Map.get(metadata, "build_tools", []), do: String.to_atom(tool)

    dependencies =
      for dependency <- release.dependencies do
        options = [
          hex: String.to_atom(dependency.package),
          repo: "hexpm",
          optional: dependency.optional
        ]

        {String.to_atom(dependency.app), dependency.requirement, options}
      end

    {:hex, String.to_atom(package), version, hex(release.inner_checksum), managers, dependencies,
     "hexpm", checksum}
  end

  defp constraint(app, requirement) do
    case HexSolver.parse_constraint(requirement) do
      {:ok, constraint} -> constraint
      :error -> throw({:invalid, "#{app} has an invalid requirement #{inspect(requirement)}"})
    end
  end

  defp hex(binary), do: Base.encode16(binary, case: :lower)

  defp fetch(name, version) do
    url = @repository <> URI.encode("#{name}-#{version}.tar")

    case Kettlecorn.HTTP.request(:get, url, receive_timeout: 60_000) do
      {:ok, %{status: 200, body: body}} -> body
      {:ok, %{status: status}} -> throw({:invalid, "#{url} returned HTTP #{status}"})
      {:error, reason} -> throw({:invalid, "cannot download #{url}: #{inspect(reason)}"})
    end
  end

  defp literal({:%{}, _meta, pairs}),
    do: Map.new(pairs, fn {k, v} -> {literal(k), literal(v)} end)

  defp literal({:{}, _meta, items}), do: items |> Enum.map(&literal/1) |> List.to_tuple()
  defp literal({left, right}), do: {literal(left), literal(right)}
  defp literal(list) when is_list(list), do: Enum.map(list, &literal/1)
  defp literal(term) when is_atom(term) or is_binary(term) or is_number(term), do: term
  defp literal(_quoted), do: throw({:invalid, "mix.lock may contain only literal terms"})
end
