defmodule Kettlecorn.Packages.Registry do
  @moduledoc false
  # The Hex registry for HexSolver, read with hex_core, which verifies each
  # package's signature with the hexpm public key. Fetched packages are kept in
  # the process dictionary of the process that runs the solver.
  @behaviour HexSolver.Registry

  @impl true
  def prefetch(packages) do
    packages
    |> Enum.map(fn {"hexpm", package} -> package end)
    |> Enum.uniq()
    |> Enum.reject(&Process.get({__MODULE__, &1}))
    |> Task.async_stream(&{&1, fetch(&1)}, max_concurrency: 8, timeout: :infinity)
    |> Enum.each(fn {:ok, {package, releases}} ->
      Process.put({__MODULE__, package}, releases)
    end)
  end

  @impl true
  def versions("hexpm", package) do
    case releases(package) do
      {:ok, releases} ->
        {:ok, releases |> Map.keys() |> Enum.map(&Version.parse!/1) |> Enum.sort(Version)}

      :error ->
        :error
    end
  end

  @impl true
  def dependencies("hexpm", package, version) do
    with {:ok, releases} <- releases(package),
         {:ok, release} <- Map.fetch(releases, to_string(version)) do
      {:ok,
       for dependency <- release.dependencies do
         if dependency.repository != "hexpm",
           do: raise("#{package} #{version} needs #{dependency.package} from another repository")

         dependency(
           dependency.app,
           dependency.package,
           dependency.requirement,
           dependency.optional
         )
       end}
    end
  end

  def dependency(app, package, requirement, optional) do
    case HexSolver.parse_constraint(requirement) do
      {:ok, constraint} ->
        %{
          repo: "hexpm",
          name: package,
          constraint: constraint,
          optional: optional,
          label: app,
          dependencies: []
        }

      :error ->
        raise("#{app} has an invalid requirement #{inspect(requirement)}")
    end
  end

  @doc "A fetched release's checksums and dependencies."
  def release(package, version) do
    {:ok, releases} = releases(package)
    Map.fetch!(releases, version)
  end

  # Fetches run in tasks, so they return failures for this process to raise.
  defp releases(package) do
    if !Process.get({__MODULE__, package}), do: prefetch([{"hexpm", package}])

    case Process.get({__MODULE__, package}) do
      {:error, message} -> raise(message)
      found -> found
    end
  end

  defp fetch(package) do
    config = Map.put(:hex_core.default_config(), :http_adapter, {Kettlecorn.Packages.HTTP, %{}})

    case :hex_repo.get_package(config, package) do
      {:ok, {200, _headers, %{releases: releases}}} ->
        index(releases)

      {:ok, {404, _headers, _body}} ->
        :error

      {:ok, {status, _headers, _body}} ->
        {:error, "the registry returned HTTP #{status} for #{package}"}

      {:error, reason} ->
        {:error, "cannot read #{package} from the registry: #{inspect(reason)}"}
    end
  end

  defp index(releases), do: {:ok, Map.new(releases, &{&1.version, release(&1)})}

  defp release(release) do
    dependencies =
      for dependency <- release.dependencies do
        %{
          package: dependency.package,
          repository: Map.get(dependency, :repository, "hexpm"),
          app: Map.get(dependency, :app, dependency.package),
          requirement: dependency.requirement,
          optional: Map.get(dependency, :optional, false)
        }
      end

    %{
      inner_checksum: release.inner_checksum,
      outer_checksum: release.outer_checksum,
      dependencies: dependencies
    }
  end
end

defmodule Kettlecorn.Packages.HTTP do
  @moduledoc false
  # hex_core's HTTP adapter, over the guest's wasi:http grant.
  @behaviour :hex_http

  @impl true
  def request(method, uri, headers, body, _config) do
    body =
      case body do
        :undefined -> []
        {_content_type, body} -> body
      end

    case Kettlecorn.HTTP.request(method, uri,
           headers: Map.to_list(headers),
           body: body,
           receive_timeout: 60_000
         ) do
      {:ok, %{status: status, headers: headers, body: body}} ->
        {:ok, {status, Map.new(headers), body}}

      {:error, reason} ->
        {:error, reason}
    end
  end

  @impl true
  def request_to_file(_method, _uri, _headers, _body, _filename, _config),
    do: {:error, :unsupported}
end
