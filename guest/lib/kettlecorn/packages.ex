defmodule Kettlecorn.Packages do
  @moduledoc false
  # Lists the Hex packages a Mix lock pins, downloads them, or resolves a
  # project's requirements into a new lock. The lock is untrusted: it is parsed
  # as literal data and never evaluated, and this guest runs no package code.

  alias Kettlecorn.Packages.{Lock, Registry}

  @workspace "/packages"
  @output @workspace <> "/output"
  @repository "https://repo.hex.pm/tarballs/"

  def run do
    Kettlecorn.Job.run(@workspace, fn request ->
      %{ok: execute(Map.put_new(request, "max_bytes", 64 * 1024 * 1024))}
    end)
  end

  defp execute(%{"action" => "plan"}),
    do: %{packages: Lock.packages(File.read!(Path.join(@workspace, "mix.lock")))}

  defp execute(%{"action" => "download", "packages" => packages, "max_bytes" => max_bytes}),
    do: download(packages, max_bytes)

  defp execute(%{
         "action" => "resolve",
         "requirements" => requirements,
         "max_bytes" => max_bytes
       }),
       do: resolve(requirements, max_bytes)

  defp download([], _remaining), do: %{}

  defp download(
         [%{"name" => name, "version" => version, "checksum" => checksum} | rest],
         remaining
       ) do
    {_path, remaining} = download(name, version, checksum, remaining)
    download(rest, remaining)
  end

  defp download(name, version, checksum, remaining) do
    url = @repository <> URI.encode("#{name}-#{version}.tar")
    File.mkdir_p!(@output)
    path = Path.join(@output, checksum <> ".tar")

    if File.exists?(path) do
      {path, remaining}
    else
      {digest, remaining} =
        File.open!(path, [:write, :binary], fn file ->
          receive_tarball(file, url, remaining)
        end)

      if hex(:crypto.hash_final(digest)) != checksum,
        do: raise("#{name} #{version} does not match its checksum")

      {path, remaining}
    end
  end

  defp receive_tarball(file, url, remaining) do
    consume = fn
      {:status, 200}, state ->
        {:cont, state}

      {:status, status}, _state ->
        raise("#{url} returned HTTP #{status}")

      {:headers, _headers}, state ->
        {:cont, state}

      {:data, chunk}, {hash, remaining} when byte_size(chunk) <= remaining ->
        :ok = IO.binwrite(file, chunk)
        {:cont, {:crypto.hash_update(hash, chunk), remaining - byte_size(chunk)}}

      {:data, _chunk}, _state ->
        raise("packages exceed the total tarball size limit")
    end

    case Kettlecorn.HTTP.stream(:get, url, {:crypto.hash_init(:sha256), remaining}, consume,
           receive_timeout: 60_000
         ) do
      {:ok, result} -> result
      {:error, reason, _state} -> raise("cannot download #{url}: #{inspect(reason)}")
    end
  end

  # Solves the requirements with Hex's solver over the registry and writes the
  # lock in Mix's format. Keeps the versions an existing lock pins, except those
  # Hex's converger would unlock. Downloads each package to read its build tools.
  defp resolve(requirements, max_bytes) do
    lock = Path.join(@workspace, "mix.lock")
    locked = if File.regular?(lock), do: Lock.packages(File.read!(lock)), else: []

    # A project's own optional dependencies are part of its build, so every root
    # is required. Optionality applies to the registry's dependency edges.
    roots =
      for %{"app" => app, "package" => package, "requirement" => requirement} <- requirements do
        Registry.dependency(app, package, requirement, false)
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

    case HexSolver.run(Registry, roots, pins, overrides) do
      {:ok, solution} -> %{lock: lock(solution, roots, max_bytes)}
      {:error, message} -> raise(message)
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

  defp lock(solution, roots, max_bytes) do
    releases =
      for {package, {version, "hexpm"}} <- solution do
        version = to_string(version)
        {package, version, Registry.release(package, version)}
      end

    # Each package's application name, as the packages that depend on it name it.
    dependency_apps =
      for {_package, _version, release} <- releases,
          dependency <- release.dependencies,
          into: %{},
          do: {dependency.package, dependency.app}

    apps = Map.merge(dependency_apps, Map.new(roots, &{&1.name, &1.label}))

    {lines, _remaining} =
      Enum.map_reduce(releases, max_bytes, fn {package, version, release}, remaining ->
        app = Map.get(apps, package, package)
        {entry, remaining} = entry(package, version, release, remaining)
        {{app, ~s(  "#{app}": #{inspect(entry, limit: :infinity)},\n)}, remaining}
      end)

    lines = lines |> Enum.sort() |> Enum.map(&elem(&1, 1))
    IO.iodata_to_binary(["%{\n", lines, "}\n"])
  end

  defp entry(package, version, release, remaining) do
    checksum = hex(release.outer_checksum)
    {path, remaining} = download(package, version, checksum, remaining)
    {:ok, %{metadata: metadata}} = :hex_tarball.unpack(File.read!(path), :memory)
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

    entry =
      Lock.entry(package, version, hex(release.inner_checksum), managers, dependencies, checksum)

    {entry, remaining}
  end

  defp hex(binary), do: Base.encode16(binary, case: :lower)
end
